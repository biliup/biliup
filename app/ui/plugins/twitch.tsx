'use client'
import React, { useEffect } from 'react'
import { Form, useFormApi } from '@douyinfe/semi-ui'
import CookieFilePickerButton from '../CookieFilePickerButton'
import PlatformPanel from './PlatformPanel'
import { pluginSwitchInitValue } from './index'
import { useTools } from '@/app/lib/tools'

type Props = {
  entity: any
  list: any
  initValues?: Record<string, any>
  bare?: boolean
}

const Twitch: React.FC<Props> = props => {
  const { initValues, bare } = props
  const formApi = useFormApi()
  const { tools } = useTools()

  useEffect(() => {
    if (initValues) {
      Object.entries(initValues).forEach(([key, value]) => {
        formApi.setValue(key, value)
      })
    }
  }, [initValues, formApi])

  return (
    <>
      <PlatformPanel header="Twitch" itemKey="twitch" bare={bare}>
        <Form.Switch
          field="twitch_danmaku"
          extraText="录制 Twitch 弹幕，默认关闭"
          label="录制弹幕（twitch_danmaku）"
        />
        <Form.Switch
          initValue={pluginSwitchInitValue(props, 'twitch_disable_ads')}
          field="twitch_disable_ads"
          extraText={
            <div style={{ fontSize: '14px' }}>
              默认开启。去广告的原理是遇到广告就断开重连，因此<strong>录像会在每次广告处分段</strong>。
              <br />
              关闭后录像不再因广告分段，但广告时段会录成紫色的「Commercial Time」画面。
              <br />
              更好的办法是开通 Twitch Turbo 会员并在下方填入 Twitch Cookie，可直接免广告。
              <br />
              <strong>仅下载插件为 streamlink 或 ffmpeg 时生效</strong>；默认的 mesio 和 stream-gears 直接拉流，此开关不起作用。
              {tools?.is_mobile ? (
                <>
                  <br />
                  移动端使用内置纯 Rust GQL + Usher 引擎经 <strong>mesio</strong> 拉流，无需安装 streamlink 或 yt-dlp。
                </>
              ) : null}
            </div>
          }
          label="去除广告（twitch_disable_ads）"
          fieldStyle={{
            alignSelf: 'stretch',
            padding: 0,
          }}
        />
        <Form.Input
          field="user.twitch_cookie"
          mode="password"
          extraText={
            <div style={{ fontSize: '14px' }}>
              <div style={{ marginBottom: 6 }}>
                <CookieFilePickerButton
                  target="twitch-token"
                  label="从文件提取 auth-token"
                  notifySuccess
                  onParsed={(parsed) => {
                    formApi.setValue('user.twitch_cookie', parsed.value)
                  }}
                />
              </div>
              <strong>仅限 Twitch Turbo 会员</strong>：填入后可大幅减少录像中的广告。
              <br />
              此处填的是 auth-token 的值，不是整段 Cookie（从 Cookie 文件导入时会自动提取 <code>auth-token</code>）。获取方式：浏览器打开 twitch.tv，按 F12
              打开控制台，执行：
              <br />
              <code style={{ color: 'var(--semi-color-primary)' }}>
                {`document.cookie.split("; ").find(item => item.startsWith("auth-token="))?.split("=")[1]`}
              </code>
              <br />
              该值会过期（作者实测可用四个月以上）；失效后日志会输出警告并忽略它继续录制，请及时更换。
              <br />
              <strong>仅下载插件为 streamlink 或 ffmpeg 时生效</strong>{tools?.is_mobile ? '（移动端默认走内置 mesio 引擎，此项不生效）' : ''}。
            </div>
          }
          label="Twitch Cookie（twitch_cookie）"
          style={{ width: '100%' }}
          fieldStyle={{
            alignSelf: 'stretch',
            padding: 0,
          }}
        />
      </PlatformPanel>
    </>
  )
}

export default Twitch
