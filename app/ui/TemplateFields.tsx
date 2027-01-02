import React, { useState, useRef } from 'react'
import { FormFCChild } from '@douyinfe/semi-ui/lib/es/form'
import {
  IconChevronDown,
  IconChevronUp,
  IconMinusCircle,
  IconPlusCircle,
} from '@douyinfe/semi-icons'
import {
  Avatar,
  Button,
  Collapsible,
  Form,
  InputGroup,
  Space,
  Typography,
  ArrayField,
  Notification,
  ScrollList,
  ScrollItem,
  // TextArea,
  useFormState,
} from '@douyinfe/semi-ui'
import { BiliType, StudioEntity } from '../lib/api-streamer'
import { useBiliUsers, useTypeTree } from '../lib/use-streamers'
import { errorMessage } from '../lib/use-fleet'

/** 切换手动投稿模板时清空上次勾选的文件列表，避免跨模板误投重复录像 */
export function nextTemplateDialogSelection(
  previousTemplateId: number | undefined,
  nextTemplateId: number,
  previousSelection: (string | number)[],
): (string | number)[] {
  if (previousTemplateId !== nextTemplateId) {
    return []
  }
  return previousSelection
}

/** 删除投稿模板并捕获 409 等服务端错误弹出提示，避免未捕获 Promise 拒绝 */
export async function deleteTemplateSafely(
  deleteFn: (id: number) => Promise<unknown>,
  id: number,
  handlers?: {
    onSuccess?: () => void
    onError?: (message: string) => void
  },
): Promise<boolean> {
  try {
    await deleteFn(id)
    handlers?.onSuccess?.()
    return true
  } catch (e: unknown) {
    const message = errorMessage(e) || '删除模板失败，请稍后重试'
    handlers?.onError?.(message)
    return false
  }
}

/** 校验并解析编辑页的 `?id=` 查询参数；缺失或非正整数时返回 null */
export function parseTemplateEditId(rawId: string | null): number | null {
  if (rawId === null || !rawId.trim()) return null
  const parsed = Number(rawId)
  return Number.isInteger(parsed) && parsed > 0 ? parsed : null
}

/** 分区树不可用（无可用 B 站账号 / 接口报错）或旧 tid 已不在分区树中时，降级为直接填写数字 tid */
export function resolveTemplateTidField(
  tid: number | null | undefined,
  typeTree: { value: number; children?: BiliType[] }[] | undefined,
): { plainTid: boolean; tidValue: number | [number, number] | undefined; missingParent: boolean } {
  if (!typeTree || typeTree.length === 0) {
    return { plainTid: true, tidValue: tid ?? undefined, missingParent: false }
  }
  if (tid === null || tid === undefined) {
    return { plainTid: false, tidValue: undefined, missingParent: false }
  }
  const parent = typeTree.find((tt) => tt.children?.some((ct) => ct.id === tid))?.value
  if (parent === undefined) {
    return { plainTid: true, tidValue: tid, missingParent: true }
  }
  return { plainTid: false, tidValue: [parent, tid], missingParent: false }
}

/** 从 Cascader `[parent, child]` 或 plainTid 数字输入中统一提取二级分区 tid */
export function extractTidFromFormValue(tidFieldValue: unknown): number {
  return Array.isArray(tidFieldValue) ? Number(tidFieldValue[1]) : Number(tidFieldValue)
}

type TemplateFormValues = Partial<Omit<StudioEntity,
  'id' | 'tid' | 'charging_pay' | 'no_reprint' | 'is_only_self' | 'dtime' | 'credits' | 'uploader'
>> & {
  tid?: unknown
  sound?: unknown
  interaction?: unknown
  charging_pay?: boolean
  no_reprint?: boolean
  is_only_self?: boolean
  isDtime?: boolean
  dtime?: number | null
  credits?: StudioEntity['credits'] | null
  uploader?: string | null
}

/** 模板的 API 数据 → 新建、编辑共用的表单字段。不要把源模板 ID 放进表单。 */
export function templateToFormValues(
  template: StudioEntity,
  tidValue: ReturnType<typeof resolveTemplateTidField>['tidValue'],
) {
  // 接口返回的互动开关是布尔值，其余开关是 0 / 1。
  const flagOn = (flag: unknown) => flag === 1 || flag === true
  return {
    template_name: template.template_name,
    user_cookie: template.user_cookie,
    copyright: template.copyright,
    copyright_source: template.copyright_source,
    tid: tidValue,
    tid_v2: template.tid_v2,
    cover_path: template.cover_path,
    title: template.title,
    description: template.description,
    dynamic: template.dynamic,
    tags: [...(template.tags ?? [])],
    sound: (flagOn(template.dolby) ? ['dolby'] : []).concat(flagOn(template.hires) ? ['hires'] : []),
    interaction: (flagOn(template.up_close_danmu) ? ['up_close_danmu'] : [])
      .concat(flagOn(template.up_close_reply) ? ['up_close_reply'] : [])
      .concat(flagOn(template.up_selection_reply) ? ['up_selection_reply'] : []),
    charging_pay: flagOn(template.charging_pay),
    no_reprint: flagOn(template.no_reprint),
    is_only_self: flagOn(template.is_only_self),
    mission_id: template.mission_id,
    dtime: template.dtime,
    isDtime: Boolean(template.dtime),
    credits: Array.isArray(template.credits) ? template.credits.map(credit => ({ ...credit })) : null,
    uploader: template.uploader,
    extra_fields: template.extra_fields,
  }
}

/** 只给副本回填仍登记的账号；account:current 是编辑专用占位值，新建时无法解析。 */
export function copyTemplateFormValues(
  template: StudioEntity,
  tidValue: ReturnType<typeof resolveTemplateTidField>['tidValue'],
  registeredAccounts: readonly string[],
) {
  const values = templateToFormValues(template, tidValue)
  const account = values.user_cookie
  const canCopyAccount = Boolean(account && account !== 'account:current' && registeredAccounts.includes(account))
  return {
    ...values,
    template_name: `${values.template_name} - 副本`,
    user_cookie: canCopyAccount ? account : undefined,
  }
}

/** 只有编辑页允许传入目标 ID。新建（含复制）始终省略 ID，防止覆盖源模板。 */
export function buildTemplatePayload(values: TemplateFormValues, editId?: number) {
  const hasFlag = (list: unknown, key: string) => Array.isArray(list) && list.includes(key) ? 1 : 0
  return {
    ...(editId === undefined ? {} : { id: editId }),
    template_name: values.template_name,
    user_cookie: values.user_cookie,
    copyright: values.copyright,
    copyright_source: values.copyright_source ?? '',
    tid: extractTidFromFormValue(values.tid),
    tid_v2: values.tid_v2 ?? null,
    cover_path: values.cover_path ?? '',
    title: values.title ?? '',
    description: values.description ?? '',
    dynamic: values.dynamic ?? '',
    tags: values.tags ?? [],
    dolby: hasFlag(values.sound, 'dolby'),
    hires: hasFlag(values.sound, 'hires'),
    up_selection_reply: hasFlag(values.interaction, 'up_selection_reply'),
    up_close_reply: hasFlag(values.interaction, 'up_close_reply'),
    up_close_danmu: hasFlag(values.interaction, 'up_close_danmu'),
    charging_pay: values.charging_pay ? 1 : 0,
    no_reprint: values.no_reprint ? 1 : 0,
    is_only_self: values.is_only_self ? 1 : 0,
    mission_id: values.mission_id,
    dtime: values.isDtime ? values.dtime ?? null : null,
    credits: values.credits ?? null,
    uploader: values.uploader ?? null,
    extra_fields: values.extra_fields ?? '',
  }
}

/** 把已保存的定时发布延迟 dtime(秒)换算成滚轮的「小时 / 分钟」;没有或不在可选范围内时用默认的 4 小时 0 分 */
export function delayFromDtime(dtime: unknown): { hours: number; minutes: number } {
  if (typeof dtime === 'number' && Number.isFinite(dtime) && dtime > 0) {
    const hours = Math.floor(dtime / 3600)
    const minutes = Math.floor((dtime % 3600) / 60)
    if (hours >= 4 && hours < 24 * 15) {
      return { hours, minutes: Math.floor(minutes / 5) * 5 }
    }
  }
  return { hours: 4, minutes: 0 }
}

export function dtimeFromDelay(hours: number, minutes: number): number {
  return hours * 3600 + minutes * 60
}

/** 滚轮改动小时或分钟时立即换算新的 dtime 秒数，无需额外点击内部小「确认」按钮才写入表单 */
export function applyDtimeWheelChange(
  current: { hours: number; minutes: number },
  patch: { hours?: number; minutes?: number },
): { hours: number; minutes: number; dtime: number } {
  const hours = patch.hours ?? current.hours
  const minutes = patch.minutes ?? current.minutes
  return { hours, minutes, dtime: dtimeFromDelay(hours, minutes) }
}

type TemplateFieldsProps = FormFCChild<StudioEntity & { isDtime: boolean }> & {
  /** 替换「投稿账号」一栏（Fleet 控制面按节点上报的 mid 选账号，而不是本机的凭据文件） */
  accountField?: React.ReactNode
  /** 分区树拉不到时（本机没有 B 站账号）改为直接填分区 ID，值是数字而不是 [父, 子] */
  plainTid?: boolean
}

const TemplateFields: React.FC<TemplateFieldsProps> = ({
  formState,
  formApi,
  values,
  accountField,
  plainTid,
}) => {
  const {
    Section,
    Input,
    DatePicker,
    TimePicker,
    Select,
    Switch,
    InputNumber,
    Checkbox,
    CheckboxGroup,
    RadioGroup,
    Radio,
    Cascader,
    TagInput,
    TextArea,
  } = Form
  const { Text } = Typography
  const { typeTree, isError, isLoading } = useTypeTree()
  const treeData = typeTree?.map((type: BiliType) => {
    return {
      ...type,
      children: type.children.map(cType => {
        return {
          label: (
            <>
              {cType.name}{' '}
              <Text type="quaternary" size="small">
                {cType.desc}
              </Text>
            </>
          ),
          value: cType.id,
        }
      }),
    }
  })
  const collapsed = (
    <>
      <CheckboxGroup
        field="sound"
        options={[
          { label: '杜比音效', value: 'dolby' },
          { label: 'Hi-Res无损音质', value: 'hires' },
        ]}
        direction="horizontal"
        label="音效设置"
      />
      <CheckboxGroup
        field="interaction"
        options={[
          { label: '关闭弹幕', value: 'up_close_danmu' },
          { label: '关闭评论', value: 'up_close_reply' },
          { label: '开启精选评论', value: 'up_selection_reply' },
        ]}
        direction="horizontal"
        label="互动设置"
      />
      <Input field="dynamic" label="粉丝动态" style={{ width: '100%', maxWidth: 464 }} />
      <Form.Select
        field="uploader"
        label="上传插件"
        initValue={values.uploader ?? 'biliup-rs'}
        style={{ width: '100%', maxWidth: 250 }}
        showClear
      >
        <Form.Select.Option value="bili_web">bili_web</Form.Select.Option>
        <Form.Select.Option value="biliup-rs">biliup-rs</Form.Select.Option>
        <Form.Select.Option value="Noop">Noop</Form.Select.Option>
      </Form.Select>
      <Switch field="no_reprint" label="自制声明" />
      <Switch field="is_only_self" label="仅自己可见" />
      <Form.Switch field="charging_pay" label="开启充电面板" />
      <ArrayField field="credits">
        {({ add, arrayFields }) => (
          <Form.Section text="简介@替换">
            <div className="semi-form-field-extra" style={{ fontSize: '14px' }}>
              如需在简介中@别人，请使用此项。示例：
              <br />
              简介：{'\u007B'}streamer{'\u007D'}主播直播间地址：{'\u007B'}url{'\u007D'} 【@credit】
              <br />
              其中的&quot;@credits&quot;会依次替换为下面输入的@
            </div>
            <Button icon={<IconPlusCircle />} onClick={() => add()} theme="light">
              添加行
            </Button>
            {arrayFields.map(({ field, key, remove }, i) => (
              <div key={key} style={{ width: '100%', display: 'flex' }}>
                <InputGroup>
                  <Input field={`${field}.username`} label="需要@的用户名" placeholder="username" />
                  <Input field={`${field}.uid`} label="需要@的uid" placeholder="uid" />
                </InputGroup>
                <Button
                  type="danger"
                  theme="borderless"
                  icon={<IconMinusCircle />}
                  onClick={remove}
                  style={{ margin: 12 }}
                />
              </div>
            ))}
          </Form.Section>
        )}
      </ArrayField>
    </>
  )
  const [isOpen, setOpen] = useState(false)
  const { biliUsers } = useBiliUsers()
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
  const currentAccount = formApi.getValue('user_cookie')
  const accountOptions =
    currentAccount === 'account:current'
      ? [{ value: currentAccount, label: '保留当前账号' }, ...(list ?? [])]
      : list
  const toggle = () => {
    setOpen(!isOpen)
    formApi.scrollToField('isDtime')
  }
  const scrollStyle = {
    border: 'unset',
    boxShadow: 'unset',
    width: 300,
    height: 300,
  }
  const allowedHoursList = new Array(24 * 15).fill(0).map((_, i) => {
    return {
      value: i,
      text: `${i}小时`,
      disabled: i < 4 || i >= 24 * 15,
    }
  })
  const allowedMinutesList = new Array(60 / 5).fill(0).map((_, i) => {
    return {
      value: i * 5,
      text: `${i * 5}分钟`,
    }
  })
  // 滚轮的初始选中值取自表单里已有的 dtime(编辑模板时)。Semi Form 在构造时就把 initValues 放进
  // store,首次渲染即可读到,直接作为 useState 初始值,不必挂载后在 effect 里再 setState 一轮
  const initialDelay = delayFromDtime(formApi.getValue('dtime'))
  const [selectedHours, setSelectedHours] = useState(() => initialDelay.hours)
  const [selectedMinutes, setSelectedMinutes] = useState(() => initialDelay.minutes)
  const hoursRef = useRef(selectedHours)
  const minutesRef = useRef(selectedMinutes)

  const commitWheelDelay = (patch: { hours?: number; minutes?: number }) => {
    const next = applyDtimeWheelChange(
      { hours: hoursRef.current, minutes: minutesRef.current },
      patch,
    )
    hoursRef.current = next.hours
    minutesRef.current = next.minutes
    setSelectedHours(next.hours)
    setSelectedMinutes(next.minutes)
    formApi.setValue('dtime', next.dtime)
    return next
  }

  return (
    <>
      <Section text={'基本信息'}>
        <Input
          rules={[{ required: true }]}
          field="template_name"
          label="模板名称"
          style={{ width: '100%', maxWidth: 464 }}
        />
        {accountField ?? (
          <Form.Select
            rules={[{ required: true }]}
            field="user_cookie"
            label={{ text: '投稿账号' }}
            style={{ width: '100%', maxWidth: 176 }}
            optionList={accountOptions}
          />
        )}
      </Section>
      <Section text={'基本设置'}>
        <Input
          field="title"
          label="视频标题"
          style={{ width: '100%', maxWidth: 464 }}
          placeholder="稿件标题"
          extraText={
            <div style={{ fontSize: 14 }}>
              {'\u007B'}streamer{'\u007D'}: 录播备注
              <br />
              {'\u007B'}title{'\u007D'}: 直播标题
              <br />
              %Y-%m-%d %H_%M_%S: 开始录制时的 年-月-日 时_分_秒
            </div>
          }
        />
        <RadioGroup
          field="copyright"
          label="类型"
          direction="vertical"
          initValue={formApi.getValue('copyright') ?? 2}
          extraText={<div style={{ fontSize: 14 }}>如不填写转载来源默认为直播间地址</div>}
        >
          <Radio value={2} style={{ alignItems: 'center', width: '100%' }} addonStyle={{ display: 'flex', alignItems: 'center', flex: 1, minWidth: 0 }}>
            <span style={{ flexShrink: 0 }}>转载</span>
            <Input
              field="copyright_source"
              onClick={() => formApi.setValue('copyright', 2)}
              placeholder="转载视频请注明来源（例：转自http://www.xx.com/yy）注明来源会更快地通过审核哦"
              noLabel
              fieldStyle={{ padding: 0, marginLeft: 12, flex: 1, minWidth: 0, maxWidth: 560 }}
            />
          </Radio>
          <div onClick={() => formApi.setValue('copyright_source', '')}>
            <Radio value={1}>自制</Radio>
          </div>
        </RadioGroup>
        {plainTid ? (
          <InputNumber
            field="tid"
            label="分区 ID"
            style={{ width: '100%', maxWidth: 272 }}
            placeholder="投稿分区 tid"
            extraText="本机没有可用的 B 站账号，拉不到分区列表，请直接填分区 ID"
            rules={[{ required: true }]}
          />
        ) : (
          <Cascader
            field="tid"
            label="分区"
            style={{ width: '100%', maxWidth: 272 }}
            treeData={treeData}
            placeholder="投稿分区"
            dropdownStyle={{ maxWidth: 670 }}
            rules={[{ required: true }]}
          />
        )}
        <InputNumber
          field="tid_v2"
          label="分区 tid_v2"
          style={{ width: '100%', maxWidth: 272 }}
          placeholder="可选，新版分区 ID"
          extraText="对应 B 站 tid_v2；不填则仅使用上方分区"
        />
        <TagInput
          max={12}
          maxLength={20}
          field="tags"
          label="标签"
          allowDuplicates={false}
          addOnBlur={true}
          separator=","
          placeholder="可用英文逗号分隔以批量输入标签，失焦/Enter 以保存"
          style={{ width: '100%', maxWidth: 560 }}
          rules={[{ required: true, message: 'Tag不能为空' }]}
          onExceed={v => {
            Notification.warning({
              title: '标签输入错误',
              position: 'top',
              content: '标签数量不能超过12个',
              duration: 3,
            })
          }}
          onInputExceed={v => {
            Notification.warning({
              title: '标签输入错误',
              position: 'top',
              content: '单个标签字数不能超过20',
              duration: 3,
            })
          }}
        />
        <Input
          field="cover_path"
          label="视频封面"
          style={{ width: '100%', maxWidth: 464 }}
          placeholder="/cover/up.jpg"
        />
        <TextArea
          style={{ width: '100%', maxWidth: 560 }}
          field="description"
          label="简介"
          placeholder="填写更全面的相关信息，让更多的人能找到你的视频吧"
          autosize
          maxCount={2000}
          showClear
        />
        <TextArea
          style={{ width: '100%', maxWidth: 560 }}
          field="extra_fields"
          label="额外字段"
          placeholder="Json格式，示例：{key: 'value'}"
          autosize
          maxCount={2000}
          showClear
          rules={[
            {
              validator: (rule, value) => {
                if (!value) return true;
                try {
                  JSON.parse(value);
                  return true;
                } catch (e) {
                  return false;
                }
              },
              message: '请输入正确的Json格式文本',
            }
          ]}
        />

        <div style={{ display: 'flex', alignItems: 'center', color: 'var(--semi-color-tertiary)' }}>
          <Switch
            field="isDtime"
            label={{ text: '定时发布' }}
            checkedText="｜"
            uncheckedText="〇"
            onChange={checked => {
              // 打开时滚轮已显示一个延迟（默认 4 小时），没点「确认」也按它保存；
              // 否则 dtime 为空，保存后定时发布被悄悄丢掉，再打开开关也是关的
              if (checked && !formApi.getValue('dtime')) {
                formApi.setValue('dtime', dtimeFromDelay(hoursRef.current, minutesRef.current))
              }
            }}
          />
          <span style={{ paddingLeft: 12, fontSize: 12 }}>
            (当前+2小时 ≤ 可选时间 ≤
            当前+15天，转载稿件撞车判定以过审发布时间为准。上传速度不佳的机器请谨慎开启，或设置更大的延迟时间。)
          </span>
        </div>
        {values.isDtime ? (
          <ScrollList
            style={scrollStyle}
            header={'延迟时间'}
            footer={
              <Button
                size="small"
                type="primary"
                onClick={() => {
                  const committed = commitWheelDelay({})
                  Notification.success({
                    title: '保存成功',
                    content: `延迟时间：${committed.hours}小时${committed.minutes}分钟`,
                    duration: 3,
                    position: 'top',
                  })
                }}
              >
                确认
              </Button>
            }
          >
            <ScrollItem
              mode="wheel"
              cycled={true}
              list={allowedHoursList}
              type={1}
              selectedIndex={allowedHoursList.findIndex(item => item.value === selectedHours)}
              onSelect={item => {
                commitWheelDelay({ hours: item.value })
              }}
            />
            <ScrollItem
              mode="wheel"
              cycled={true}
              list={allowedMinutesList}
              type={2}
              selectedIndex={allowedMinutesList.findIndex(item => item.value === selectedMinutes)}
              onSelect={item => {
                commitWheelDelay({ minutes: item.value })
              }}
            />
          </ScrollList>
        ) : null}
      </Section>

      <Section
        style={{ paddingBottom: 40 }}
        text={
          <div style={{ cursor: 'pointer' }} onClick={toggle}>
            更多设置{' '}
            {isOpen ? (
              <IconChevronUp style={{ marginLeft: 12 }} />
            ) : (
              <IconChevronDown style={{ marginLeft: 12 }} />
            )}
          </div>
        }
      >
        <Collapsible isOpen={isOpen} keepDOM>
          {collapsed}
        </Collapsible>
      </Section>
    </>
  )
}

export default TemplateFields
