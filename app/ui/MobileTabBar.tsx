'use client'

import type { RefObject } from 'react'
import Link from 'next/link'
import { usePathname } from 'next/navigation'
import { Download, Film, LayoutGrid, MoreHorizontal, Radio } from 'lucide-react'
import styles from './MobileTabBar.module.scss'

interface MobileTabBarProps {
  onOpenMore: () => void
  fleetMode?: boolean
  moreOpen?: boolean
  moreButtonRef?: RefObject<HTMLButtonElement | null>
  inert?: boolean
  ariaHidden?: boolean
}

const matchesRoute = (pathname: string, href: string) => {
  const baseHref = href.split('?')[0]
  return baseHref === '/'
    ? pathname === '/'
    : pathname === baseHref || pathname.startsWith(baseHref + '/')
}

export default function MobileTabBar({
  onOpenMore,
  fleetMode = false,
  moreOpen = false,
  moreButtonRef,
  inert = false,
  ariaHidden = false,
}: MobileTabBarProps) {
  const pathname = usePathname()

  const liveHref = fleetMode ? '/nodes?tab=rooms' : '/streamers'

  const tabs = [
    {
      key: 'overview',
      href: '/',
      label: '概览',
      active: matchesRoute(pathname, '/'),
      icon: <LayoutGrid size={20} strokeWidth={1.75} aria-hidden="true" />,
    },
    {
      key: 'live',
      href: liveHref,
      label: '直播',
      active: fleetMode
        ? matchesRoute(pathname, '/nodes')
        : matchesRoute(pathname, '/streamers'),
      icon: <Radio size={20} strokeWidth={1.75} aria-hidden="true" />,
    },
    {
      key: 'downloads',
      href: '/downloads',
      label: '下载',
      active: matchesRoute(pathname, '/downloads'),
      icon: <Download size={20} strokeWidth={1.75} aria-hidden="true" />,
    },
    {
      key: 'media',
      href: '/sessions',
      label: '媒体',
      active: matchesRoute(pathname, '/sessions'),
      icon: <Film size={20} strokeWidth={1.75} aria-hidden="true" />,
    },
  ]

  return (
    <nav
      className={styles.tabBar}
      aria-label="移动端快捷导航"
      inert={inert}
      aria-hidden={ariaHidden || undefined}
    >
      {tabs.map((tab) => (
        <Link
          key={tab.key}
          href={tab.href}
          prefetch={false}
          aria-current={tab.active ? 'page' : undefined}
          className={`${styles.tab} ${tab.active ? styles.tabActive : ''}`}
        >
          <span className={styles.icon}>{tab.icon}</span>
          <span className={styles.label}>{tab.label}</span>
        </Link>
      ))}
      <button
        ref={moreButtonRef}
        type="button"
        className={`${styles.tab} ${moreOpen ? styles.tabActive : ''}`}
        onClick={onOpenMore}
        aria-label="打开完整导航菜单"
        aria-expanded={moreOpen}
        aria-controls="app-mobile-navigation"
      >
        <span className={styles.icon}>
          <MoreHorizontal size={20} strokeWidth={1.75} aria-hidden="true" />
        </span>
        <span className={styles.label}>更多</span>
      </button>
    </nav>
  )
}
