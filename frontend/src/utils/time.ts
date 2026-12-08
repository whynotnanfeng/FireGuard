/**
 * 服务端时间解析与本地展示（P-B10）。
 *
 * 存储统一为 UTC epoch 毫秒，API 输出统一为
 * `YYYY-MM-DDTHH:MM:SS.mmm+08:00`（`fg_domain::time::ms_to_iso`）。
 * 解析层仍兼容三类历史输入：
 * - epoch 毫秒（number）；
 * - 带偏移的 ISO8601（`+08:00` / `Z`）；
 * - 旧的无偏移北京时间字符串（按 `+08:00` 解释）。
 *
 * 无偏移字符串直接交给 `new Date()` 会被按浏览器本地时区解释，换一台时区不同的
 * 电脑就会偏移；这里统一按服务器时区（+08:00）解释，再转成本地时间展示。
 */

const SERVER_UTC_OFFSET = '+08:00'

// 兼容空格分隔、任意位小数秒、`Z` / `±HH:MM` / `±HHMM` 偏移。
const ISO_LIKE =
  /^(\d{4}-\d{2}-\d{2})[T ](\d{2}:\d{2}:\d{2})(?:\.(\d+))?(Z|[+-]\d{2}:?\d{2})?$/

/**
 * 解析服务端时间字符串（也接受 epoch 毫秒或已有 `Date`）。
 *
 * @returns 合法时间返回 `Date`，空值或无法解析返回 `null`。
 */
export function parseServerTime(
  value: string | number | Date | null | undefined,
): Date | null {
  if (value === null || value === undefined || value === '') return null
  if (value instanceof Date) return Number.isNaN(value.getTime()) ? null : value
  if (typeof value === 'number') {
    const date = new Date(value)
    return Number.isNaN(date.getTime()) ? null : date
  }
  const text = String(value).trim()
  if (!text) return null

  const match = ISO_LIKE.exec(text)
  if (match) {
    const [, datePart, timePart, fraction = '', offset] = match
    // JavaScript 只保证 3 位小数秒，先补齐/截断，避免部分浏览器解析失败。
    const millis = fraction.padEnd(3, '0').slice(0, 3)
    const zone = offset ? normalizeOffset(offset) : SERVER_UTC_OFFSET
    const date = new Date(`${datePart}T${timePart}.${millis}${zone}`)
    if (!Number.isNaN(date.getTime())) return date
  }

  const fallback = new Date(text)
  return Number.isNaN(fallback.getTime()) ? null : fallback
}

/** 按浏览器本地时区格式化为日期时间；无效输入返回空串。 */
export function formatDateTime(
  value: string | number | Date | null | undefined,
): string {
  const date = parseServerTime(value)
  return date ? date.toLocaleString() : ''
}

/** 按浏览器本地时区格式化为 `HH:mm:ss`；无效输入返回空串。 */
export function formatClock(
  value: string | number | Date | null | undefined,
): string {
  const date = parseServerTime(value)
  if (!date) return ''
  const pad = (part: number) => String(part).padStart(2, '0')
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`
}

function normalizeOffset(offset: string): string {
  if (offset === 'Z' || offset.length === 5) return offset
  return `${offset.slice(0, 3)}:${offset.slice(3)}`
}
