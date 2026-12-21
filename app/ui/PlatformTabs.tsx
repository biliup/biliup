'use client'
import type { ComponentType } from 'react'
import dashboard from '@/app/styles/dashboard.module.scss'

export interface PlatformTabPanel {
  key: string
  name: string
  Component: ComponentType<any>
}

/**
 * 平台设置两栏布局：左列平台列表 + 右栏全量挂载的平台面板。
 * 严禁卸载未选中面板（只切 hidden），否则 Semi Form 会注销字段并在整表保存时清空其他平台配置。
 */
export default function PlatformTabs({
  panels,
  activeKey,
  onChange,
  entity,
  list,
}: {
  panels: readonly PlatformTabPanel[]
  activeKey: string
  onChange: (key: string) => void
  entity: unknown
  list: unknown[]
}) {
  return (
    <div className={dashboard.platformLayout} data-tab="platform">
      <nav className={dashboard.platformNav} aria-label="平台列表">
        {panels.map((p) => (
          <button
            key={p.key}
            type="button"
            className={`${dashboard.platformNavItem} ${activeKey === p.key ? dashboard.platformNavItemActive : ''}`}
            aria-pressed={activeKey === p.key}
            onClick={() => onChange(p.key)}
          >
            {p.name}
          </button>
        ))}
      </nav>
      <div className={dashboard.platformBody}>
        {panels.map((p) => (
          <section
            key={p.key}
            className={dashboard.platformPanel}
            hidden={activeKey !== p.key}
            aria-label={p.name}
            data-platform={p.key}
          >
            <p.Component entity={entity} list={list} bare />
          </section>
        ))}
      </div>
    </div>
  )
}
