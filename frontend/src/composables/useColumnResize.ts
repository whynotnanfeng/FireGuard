/**
 * 表头列宽拖动调整。
 *
 * 用法：在表格外层容器上加 `ref="tableWrap"`，并把 `a-table` 的 `columns`
 * 数组传入本 composable。挂载后在每个表头单元格右侧注入拖动手柄，拖动即
 * 修改对应列的宽度（同时更新 `columns[i].width`，数据刷新后保持本次调整）。
 *
 * 不写入 localStorage/后端：页面重新打开（组件重新挂载）时 columns 回到
 * 各页面定义的默认宽度。
 */
import { onBeforeUnmount, onMounted, type Ref } from 'vue'

interface ResizableColumn {
  width?: number | string
  [key: string]: unknown
}

const HANDLE_CLASS = 'col-resize-handle'
const MIN_COLUMN_WIDTH = 60

export function useColumnResize<T extends ResizableColumn>(
  container: Ref<HTMLElement | null>,
  columns: T[],
  minWidth = MIN_COLUMN_WIDTH,
) {
  let active: { index: number; startX: number; startWidth: number } | null = null
  let observer: MutationObserver | null = null
  let rafId = 0
  let disposed = false

  function decorate() {
    const root = container.value
    if (!root || disposed) return
    const rows = root.querySelectorAll<HTMLElement>('.ant-table-thead > tr')
    rows.forEach((row) => {
      if (row.classList.contains('ant-table-measure-row')) return
      const cells = Array.from(row.children).filter(
        (el): el is HTMLElement => el.tagName === 'TH',
      )
      cells.forEach((th, index) => {
        if (index >= columns.length) return
        if (!th.classList.contains('col-resizable')) {
          th.classList.add('col-resizable')
        }
        th.dataset.colIndex = String(index)
        if (!th.querySelector(`:scope > .${HANDLE_CLASS}`)) {
          const handle = document.createElement('span')
          handle.className = HANDLE_CLASS
          handle.dataset.colIndex = String(index)
          handle.setAttribute('aria-hidden', 'true')
          handle.title = '拖动调整列宽'
          th.appendChild(handle)
        } else {
          const handle = th.querySelector<HTMLElement>(`:scope > .${HANDLE_CLASS}`)
          if (handle) handle.dataset.colIndex = String(index)
        }
      })
    })
  }

  function scheduleDecorate() {
    if (rafId) return
    rafId = window.requestAnimationFrame(() => {
      rafId = 0
      decorate()
    })
  }

  function onPointerMove(event: PointerEvent) {
    if (!active) return
    const root = container.value
    if (!root) return
    const { index, startX, startWidth } = active
    const next = Math.max(minWidth, Math.round(startWidth + event.clientX - startX))
    const column = columns[index]
    if (column) column.width = next
    root.querySelectorAll<HTMLElement>(`th[data-col-index="${index}"]`).forEach((th) => {
      th.style.width = `${next}px`
      th.style.minWidth = `${next}px`
    })
    root.querySelectorAll<HTMLTableElement>('table').forEach((table) => {
      const cols = table.querySelectorAll<HTMLTableColElement>('colgroup > col')
      const col = cols[index]
      if (col) col.style.width = `${next}px`
    })
  }

  function finishDrag() {
    active = null
    document.body.classList.remove('col-resizing')
    window.removeEventListener('pointermove', onPointerMove)
  }

  function onPointerUp() {
    finishDrag()
  }

  function onPointerDown(event: PointerEvent) {
    const target = event.target as HTMLElement | null
    const handle = target?.closest(`.${HANDLE_CLASS}`) as HTMLElement | null
    if (!handle) return
    const th = handle.closest('th') as HTMLElement | null
    if (!th) return
    const index = Number(handle.dataset.colIndex)
    if (!Number.isInteger(index) || index < 0 || index >= columns.length) return
    event.preventDefault()
    event.stopPropagation()
    active = {
      index,
      startX: event.clientX,
      startWidth: th.getBoundingClientRect().width,
    }
    document.body.classList.add('col-resizing')
    window.addEventListener('pointermove', onPointerMove)
    window.addEventListener('pointerup', onPointerUp, { once: true })
  }

  function onClickCapture(event: MouseEvent) {
    const target = event.target as HTMLElement | null
    if (target?.closest(`.${HANDLE_CLASS}`)) {
      event.preventDefault()
      event.stopPropagation()
    }
  }

  onMounted(() => {
    const root = container.value
    if (!root) return
    root.addEventListener('pointerdown', onPointerDown)
    root.addEventListener('click', onClickCapture, true)
    decorate()
    observer = new MutationObserver(scheduleDecorate)
    observer.observe(root, { childList: true, subtree: true })
    scheduleDecorate()
  })

  onBeforeUnmount(() => {
    disposed = true
    if (rafId) window.cancelAnimationFrame(rafId)
    observer?.disconnect()
    observer = null
    const root = container.value
    root?.removeEventListener('pointerdown', onPointerDown)
    root?.removeEventListener('click', onClickCapture, true)
    window.removeEventListener('pointermove', onPointerMove)
    window.removeEventListener('pointerup', onPointerUp)
    document.body.classList.remove('col-resizing')
  })
}
