/** Only a confirmed platform receipt can produce an external playback link. */
export function archiveHref(archive?: string | null, part?: number | null) {
  if (!archive || !/^(BV[A-Za-z0-9]+|av[1-9]\d*)$/.test(archive)) return null
  return `https://www.bilibili.com/video/${archive}${part && part > 0 ? `?p=${part}` : ''}`
}
