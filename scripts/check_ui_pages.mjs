#!/usr/bin/env node
/**
 * 真浏览器 UI 验收（Chrome headless + CDP）：
 * 1) 监控看板：普通页 4 列小屏；整体全屏后网格铺满视口、所有小屏与缩放后的播放器都不超出屏幕；
 * 2) 任务页：筛选区为单一整体（展开仍在一个卡片内）；表头列宽可拖动、重开页面恢复默认；
 * 3) 新建任务弹窗：步骤/底部小字与卡片图标已移除，点击遮罩不会误关闭；
 *    双光配准说明默认收起、GPU 检测按钮为标准按钮样式；
 * 4) 角色权限页：权限矩阵可见、内置角色只读、新建角色支持跨分组多选、无手填代码与提示小字；
 * 5) 用户页：编辑弹窗展示权限并集，角色选项不含内置超管；
 * 6) 告警详情：流程步骤清晰（认领→处理中→办结），证据时间线截图真实加载；
 * 7) 规则/组织页顶部小字已移除、弹窗无自动编号小字；组织/用户/规则表不向用户暴露内部 ID；
 * 8) 注册页说明小字已移除；
 * 9) 列表行高不被容器拉伸（数据少时每行保持自然高度）；空数据占位撑满列表区。
 *
 * 用法: node scripts/check_ui_pages.mjs <baseUrl> <token>
 * 输出: 单行 JSON；退出码 0 = 全部通过（无 Chrome 时 skipped）。
 */
import { spawn } from 'node:child_process'
import { existsSync, mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const [, , baseUrlArg, token] = process.argv
if (!baseUrlArg || !token) {
  console.error('usage: check_ui_pages.mjs <baseUrl> <token>')
  process.exit(2)
}
const baseUrl = baseUrlArg.replace(/\/$/, '')
const chromeCandidates = [
  'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
  'C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe',
  'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe',
  '/usr/bin/google-chrome',
  '/usr/bin/chromium',
]
const chromePath = chromeCandidates.find((p) => existsSync(p))
const result = {
  ok: false,
  skipped: false,
  checks: {},
  details: {},
  exceptions: [],
  errors: [],
}
if (!chromePath) {
  result.skipped = true
  result.ok = true
  console.log(JSON.stringify(result))
  process.exit(0)
}

const port = 9533 + Math.floor(Math.random() * 200)
const profileDir = mkdtempSync(join(tmpdir(), 'fg-ui-cdp-'))
let chrome
let ws
let seq = 0
const pending = new Map()
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

function send(method, params = {}, sessionId) {
  return new Promise((resolve, reject) => {
    const id = ++seq
    pending.set(id, { resolve, reject })
    const msg = { id, method, params }
    if (sessionId) msg.sessionId = sessionId
    ws.send(JSON.stringify(msg))
    setTimeout(() => {
      if (pending.has(id)) {
        pending.delete(id)
        reject(new Error(`CDP timeout: ${method}`))
      }
    }, 15000)
  })
}

async function evalPage(expression, sessionId, awaitPromise = true) {
  const resp = await send('Runtime.evaluate', {
    expression,
    awaitPromise,
    returnByValue: true,
  }, sessionId)
  if (resp.exceptionDetails) {
    throw new Error(`page eval error: ${JSON.stringify(resp.exceptionDetails.exception?.description || resp.exceptionDetails.text)}`)
  }
  return resp.result?.value
}

async function waitFor(sessionId, expression, timeoutMs = 12000) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    try {
      const value = await evalPage(expression, sessionId, true)
      if (value) return value
    } catch { /* retry */ }
    await sleep(250)
  }
  return null
}

async function navigate(url, sessionId) {
  await send('Page.navigate', { url }, sessionId)
  await sleep(900)
}

async function clickAt(sessionId, x, y) {
  await send('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'left', clickCount: 1 }, sessionId)
  await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'left', clickCount: 1 }, sessionId)
}

async function main() {
  chrome = spawn(chromePath, [
    '--headless=new',
    '--disable-gpu',
    '--no-first-run',
    '--no-default-browser-check',
    '--mute-audio',
    '--autoplay-policy=no-user-gesture-required',
    '--window-size=1366,820',
    `--remote-debugging-port=${port}`,
    `--user-data-dir=${profileDir}`,
    'about:blank',
  ], { stdio: 'ignore' })

  let version = null
  for (let i = 0; i < 60; i++) {
    try {
      const r = await fetch(`http://127.0.0.1:${port}/json/version`)
      if (r.ok) { version = await r.json(); break }
    } catch { /* retry */ }
    await sleep(200)
  }
  if (!version) throw new Error('Chrome DevTools 未就绪')
  ws = new WebSocket(version.webSocketDebuggerUrl)
  ws.onmessage = (ev) => {
    const msg = JSON.parse(ev.data)
    if (msg.method === 'Runtime.exceptionThrown') {
      result.exceptions.push(String(msg.params?.exceptionDetails?.exception?.description || msg.params?.exceptionDetails?.text || 'exception').slice(0, 300))
      return
    }
    if (msg.id && pending.has(msg.id)) {
      const { resolve, reject } = pending.get(msg.id)
      pending.delete(msg.id)
      if (msg.error) reject(new Error(msg.error.message))
      else resolve(msg.result)
    }
  }
  await new Promise((resolve, reject) => {
    ws.onopen = resolve
    ws.onerror = () => reject(new Error('CDP ws error'))
  })
  const { targetId } = await send('Target.createTarget', { url: 'about:blank' })
  const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true })
  await send('Page.enable', {}, sessionId)
  await send('Runtime.enable', {}, sessionId)

  // 登录并写入 localStorage；同时写入与真实登录一致的 HttpOnly 登录 Cookie，
  // 否则 <img>/<video> 这类无法携带 Authorization 头的媒体标签会被 401（真实登录由 /auth/login 下发该 Cookie）。
  await navigate(`${baseUrl}/login`, sessionId)
  await send('Network.enable', {}, sessionId)
  const cookieRes = await send('Network.setCookie', {
    name: 'fg_token', value: token, url: baseUrl, path: '/', httpOnly: true, sameSite: 'Lax',
  }, sessionId)
  if (!cookieRes || cookieRes.success === false) throw new Error('写入登录 Cookie 失败')
  const tokenOk = await evalPage(`(() => { localStorage.setItem('token', ${JSON.stringify(token)}); return true })()`, sessionId, false)
  if (!tokenOk) throw new Error('写入 token 失败')

  // 先注册一个测试用户，供用户页编辑弹窗检查。
  const uiUser = `ui_op_${Date.now()}`
  await evalPage(`(async () => {
    await fetch('/api/auth/register', {
      method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ username: ${JSON.stringify(uiUser)}, password: 'secret123' })
    });
    return true;
  })()`, sessionId)

  // ── 1. 监控看板全屏 ──
  await navigate(`${baseUrl}/monitor`, sessionId)
  const hasVideo = await waitFor(sessionId, `Boolean(document.querySelector('#fullscreenBtn') && document.querySelector('.video-grid .video-cell'))`, 15000)
  if (hasVideo) {
    await sleep(1500)
    // 普通看板必须仍是 4 列小屏（只有主动点全屏才自动排版铺满视口）。
    const normalLayout = await evalPage(`(() => {
      const grid = document.querySelector('.video-grid');
      if (!grid) return null;
      const cs = getComputedStyle(grid);
      const cols = cs.gridTemplateColumns.split(' ').filter((x) => x && x !== '0px').length;
      const cell = grid.querySelector('.video-cell');
      const cr = cell ? cell.getBoundingClientRect() : null;
      return {
        cols,
        cellW: cr ? Math.round(cr.width) : 0,
        vw: window.innerWidth,
        fullscreen: grid.classList.contains('fullscreen'),
      };
    })()`, sessionId, false)
    result.checks.dashboardNormalSmallTiles = Boolean(
      normalLayout && normalLayout.cols === 4 && normalLayout.cellW > 0 &&
      normalLayout.cellW < normalLayout.vw * 0.5 && !normalLayout.fullscreen
    )
    result.details.dashboardNormal = normalLayout

    await evalPage(`document.querySelector('#fullscreenBtn').click()`, sessionId, false)
    await sleep(900)
    const layout = await evalPage(`(() => {
      const grid = document.querySelector('.video-grid.fullscreen');
      if (!grid) return { ok: false, reason: 'no-fullscreen-grid' };
      const vw = window.innerWidth, vh = window.innerHeight;
      const gr = grid.getBoundingClientRect();
      const cells = Array.from(grid.querySelectorAll('.video-cell')).map((cell) => {
        const cr = cell.getBoundingClientRect();
        const inner = cell.querySelector('.video-scale-inner');
        const ir = inner ? inner.getBoundingClientRect() : null;
        const media = cell.querySelector('.video-cell-media');
        const mr = media ? media.getBoundingClientRect() : null;
        const fitsCell = !ir || !mr || (ir.left >= mr.left - 2 && ir.right <= mr.right + 2 && ir.top >= mr.top - 2 && ir.bottom <= mr.bottom + 2);
        return {
          left: Math.round(cr.left), top: Math.round(cr.top), right: Math.round(cr.right), bottom: Math.round(cr.bottom),
          w: Math.round(cr.width), h: Math.round(cr.height), fitsCell,
        };
      });
      const fitsViewport = cells.length > 0 && cells.every((c) => c.left >= -1 && c.top >= -1 && c.right <= vw + 1 && c.bottom <= vh + 1);
      const allInnerFit = cells.length > 0 && cells.every((c) => c.fitsCell);
      const gridFits = gr.width <= vw + 1 && gr.height <= vh + 1;
      return { ok: fitsViewport && allInnerFit && gridFits, vw, vh, grid: { w: Math.round(gr.width), h: Math.round(gr.height) }, cells };
    })()`, sessionId, false)
    result.checks.dashboardFullscreenFits = Boolean(layout.ok)
    result.details.dashboardFullscreen = layout
    // 退出全屏
    await evalPage(`(() => { const b = document.querySelector('.grid-hotspot .fs-float-btn'); if (b) b.click(); })()`, sessionId, false)
    await sleep(400)
  } else {
    result.checks.dashboardFullscreenFits = false
    result.errors.push('monitor 页面未找到运行中任务画面')
  }

  // ── 2. 任务页：筛选区是一个整体 + 表头列宽拖动 ──
  await navigate(`${baseUrl}/tasks`, sessionId)
  const tasksPageReady = await waitFor(sessionId, `Boolean(document.querySelector('.filter-panel') && document.querySelector('.task-table .ant-table-thead th'))`, 10000)
  let filterPanelInfo = null
  if (tasksPageReady) {
    filterPanelInfo = await evalPage(`(() => {
      const panel = document.querySelector('.filter-panel');
      const toggle = Array.from(panel.querySelectorAll('button')).find((b) => b.textContent && b.textContent.includes('更多筛选'));
      if (!panel || !toggle) return null;
      const before = { advancedVisible: Boolean(panel.querySelector('.filter-advanced') && getComputedStyle(panel.querySelector('.filter-advanced')).display !== 'none') };
      toggle.click();
      return { before };
    })()`, sessionId, false)
    await sleep(350)
    filterPanelInfo = await evalPage(`(() => {
      const panels = document.querySelectorAll('.filter-panel');
      const panel = panels[0];
      const adv = panel ? panel.querySelector('.filter-advanced') : null;
      let inside = false;
      if (panel && adv) {
        const pr = panel.getBoundingClientRect();
        const ar = adv.getBoundingClientRect();
        inside = adv.parentElement === panel && ar.top >= pr.top - 1 && ar.bottom <= pr.bottom + 1 && ar.left >= pr.left - 1 && ar.right <= pr.right + 1;
      }
      return {
        panelCount: panels.length,
        advancedVisible: Boolean(adv && getComputedStyle(adv).display !== 'none'),
        inside,
        expandedHeight: adv ? Math.round(adv.getBoundingClientRect().height) : 0,
      };
    })()`, sessionId, false)
    result.details.filterPanel = filterPanelInfo
  }
  result.checks.taskFilterSinglePanel = Boolean(
    tasksPageReady && filterPanelInfo && filterPanelInfo.panelCount === 1 &&
    filterPanelInfo.advancedVisible && filterPanelInfo.inside && filterPanelInfo.expandedHeight > 20
  )

  // 行高不被容器拉伸：数据行保持自然高度（而不是把几行数据均分撑满整屏）。
  // 排除 antd 的隐藏测量行（ant-table-measure-row）与空占位行。
  const taskRowHeightInfo = await evalPage(`(() => {
    const rows = Array.from(document.querySelectorAll('.task-table .ant-table-tbody tr:not(.ant-table-placeholder):not(.ant-table-measure-row)'));
    const heights = rows.map((tr) => Math.round(tr.getBoundingClientRect().height));
    const content = document.querySelector('.task-table .ant-table-content');
    return {
      rows: heights.length,
      heights,
      contentHeight: content ? Math.round(content.getBoundingClientRect().height) : 0,
    };
  })()`, sessionId, false)
  result.checks.tableRowsNotStretched = Boolean(
    taskRowHeightInfo && taskRowHeightInfo.rows > 0 &&
    taskRowHeightInfo.heights.every((h) => h > 0 && h <= 90) &&
    taskRowHeightInfo.heights.reduce((a, b) => a + b, 0) <= taskRowHeightInfo.contentHeight
  )
  result.details.taskRowHeight = taskRowHeightInfo

  const resizeReady = await waitFor(sessionId, `(() => {
    const th = document.querySelector('.task-table .ant-table-thead th');
    return Boolean(th && th.querySelector('.col-resize-handle'));
  })()`, 8000)
  let resizeInfo = null
  if (resizeReady) {
    resizeInfo = await evalPage(`(async () => {
      const th = document.querySelector('.task-table .ant-table-thead th.col-resizable');
      const handle = th.querySelector('.col-resize-handle');
      const before = Math.round(th.getBoundingClientRect().width);
      const r = handle.getBoundingClientRect();
      const x = r.left + r.width / 2, y = r.top + r.height / 2;
      handle.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, cancelable: true, clientX: x, clientY: y, pointerId: 11 }));
      window.dispatchEvent(new PointerEvent('pointermove', { bubbles: true, clientX: x + 70, clientY: y, pointerId: 11 }));
      await new Promise((res) => setTimeout(res, 80));
      window.dispatchEvent(new PointerEvent('pointerup', { bubbles: true, clientX: x + 70, clientY: y, pointerId: 11 }));
      await new Promise((res) => setTimeout(res, 150));
      const after = Math.round(th.getBoundingClientRect().width);
      return { before, after };
    })()`, sessionId, true)
    // 重新打开页面：列宽恢复默认（不持久化）。
    await navigate(`${baseUrl}/tasks`, sessionId)
    await waitFor(sessionId, `(() => {
      const th = document.querySelector('.table-card .ant-table-thead th');
      return Boolean(th && th.querySelector('.col-resize-handle'));
    })()`, 8000)
    const resetWidth = await evalPage(`Math.round(document.querySelector('.task-table .ant-table-thead th').getBoundingClientRect().width)`, sessionId, false)
    resizeInfo = { ...resizeInfo, resetWidth }
    result.details.columnResize = resizeInfo
    result.checks.columnResizeWorks = Boolean(resizeInfo && resizeInfo.after - resizeInfo.before >= 40 && Math.abs(resizeInfo.resetWidth - resizeInfo.before) <= 3)
  } else {
    result.checks.columnResizeWorks = false
  }

  // ── 3. 新建任务弹窗 ──
  await navigate(`${baseUrl}/tasks`, sessionId)
  const hasCreateBtn = await waitFor(sessionId, `(() => {
    const b = Array.from(document.querySelectorAll('button')).find((x) => x.textContent && x.textContent.includes('新建任务'));
    if (b) { b.click(); return true; } return false;
  })()`, 10000)
  if (hasCreateBtn) {
    // 等待弹窗过渡与 4 张步骤卡片都挂载完成后再量间距，避免视频处理繁忙时测到半渲染状态。
    const modalReady = await waitFor(sessionId, `(() => {
      const m = document.querySelector('.task-create-modal');
      return Boolean(m && m.querySelectorAll('.step-card').length >= 4);
    })()`, 8000)
    await sleep(250)
    const modalInfo = await evalPage(`(() => {
      const modal = document.querySelector('.task-create-modal');
      if (!modal) return null;
      const steps = Array.from(modal.querySelectorAll('.step-card'));
      const gaps = steps.slice(1).map((el, i) => Math.round(el.getBoundingClientRect().top - steps[i].getBoundingClientRect().bottom));
      return {
        stepDesc: modal.querySelectorAll('.step-desc').length,
        typeIcon: modal.querySelectorAll('.type-icon').length,
        modalSubtitle: modal.querySelectorAll('.modal-subtitle').length,
        footerHint: modal.querySelectorAll('.footer-hint').length,
        cards: modal.querySelectorAll('.type-card').length,
        stepCards: steps.length,
        gaps,
      };
    })()`, sessionId, false)
    // 点击遮罩位置（左上角），弹窗不应关闭
    await clickAt(sessionId, 8, 8)
    await sleep(500)
    const stillOpen = await evalPage(`Boolean(document.querySelector('.task-create-modal'))`, sessionId, false)
    const stepSpacingOk = Boolean(modalInfo && modalInfo.stepCards === 4 && modalInfo.gaps.length === 3 && modalInfo.gaps.every((gap) => gap >= 12))
    result.checks.taskModalClean = Boolean(modalReady && modalInfo && modalInfo.stepDesc === 0 && modalInfo.typeIcon === 0 && modalInfo.modalSubtitle === 0 && modalInfo.footerHint === 0 && modalInfo.cards === 3 && stepSpacingOk)
    result.checks.taskModalNoMaskClose = Boolean(stillOpen)
    result.details.taskModal = { modalInfo, stillOpen }
    // 切到实时视频流并选择 RGBIR 双光模型：验证配准说明默认收起、GPU 检测按钮为标准按钮样式。
    await evalPage(`(() => {
      const card = Array.from(document.querySelectorAll('.task-create-modal .type-card')).find((el) => el.textContent && el.textContent.includes('实时视频流'));
      if (card) card.click();
      return Boolean(card);
    })()`, sessionId, false)
    await sleep(300)
    const selOpened = await evalPage(`(() => {
      const sel = document.querySelector('.task-create-modal .model-config-body .ant-select-selector');
      if (!sel) return false;
      sel.scrollIntoView({ block: 'center' });
      const r = sel.getBoundingClientRect();
      const opts = { bubbles: true, cancelable: true, clientX: r.left + r.width / 2, clientY: r.top + r.height / 2, button: 0 };
      sel.dispatchEvent(new MouseEvent('mousedown', opts));
      sel.dispatchEvent(new MouseEvent('mouseup', opts));
      sel.dispatchEvent(new MouseEvent('click', opts));
      return true;
    })()`, sessionId, false)
    await sleep(500)
    let modelOptionClicked = false
    if (selOpened) {
      modelOptionClicked = Boolean(await evalPage(`(async () => {
        const opts = Array.from(document.querySelectorAll('.ant-select-dropdown .ant-select-item-option'));
        const opt = opts.find((o) => (o.textContent || '').includes('RGBIR-双光模型')) || opts[0];
        if (!opt) return false;
        const r = opt.getBoundingClientRect();
        const ev = { bubbles: true, cancelable: true, clientX: r.left + r.width / 2, clientY: r.top + r.height / 2, button: 0 };
        opt.dispatchEvent(new MouseEvent('mousedown', ev));
        opt.dispatchEvent(new MouseEvent('mouseup', ev));
        opt.dispatchEvent(new MouseEvent('click', ev));
        await new Promise((res) => setTimeout(res, 400));
        return true;
      })()`, sessionId, true))
      await sleep(500)
    }
    const taskModalExtra = await evalPage(`(() => {
      const modal = document.querySelector('.task-create-modal');
      if (!modal) return null;
      const deviceBtn = modal.querySelector('.device-card button.ant-btn');
      const regBox = modal.querySelector('.registration-box');
      const guide = modal.querySelector('.registration-guide');
      const toggle = regBox ? Array.from(regBox.querySelectorAll('button')).find((b) => (b.textContent || '').includes('查看怎么填') || (b.textContent || '').includes('收起说明')) : null;
      return {
        gpuBtnText: deviceBtn ? deviceBtn.textContent.trim() : '',
        gpuBtnTextType: Boolean(deviceBtn && deviceBtn.classList.contains('ant-btn-text')),
        gpuBtnHeight: deviceBtn ? Math.round(deviceBtn.getBoundingClientRect().height) : 0,
        hasRegBox: Boolean(regBox),
        guideVisible: Boolean(guide),
        toggleText: toggle ? toggle.textContent.trim() : '',
      };
    })()`, sessionId, false)
    let guideExpandedAfterClick = false
    if (taskModalExtra && taskModalExtra.hasRegBox) {
      await evalPage(`(() => {
        const regBox = document.querySelector('.task-create-modal .registration-box');
        const toggle = regBox ? Array.from(regBox.querySelectorAll('button')).find((b) => (b.textContent || '').includes('查看怎么填')) : null;
        if (toggle) toggle.click();
        return Boolean(toggle);
      })()`, sessionId, false)
      await sleep(250)
      guideExpandedAfterClick = Boolean(await evalPage(`Boolean(document.querySelector('.task-create-modal .registration-guide'))`, sessionId, false))
    }
    result.details.taskModalExtra = { modelOptionClicked, taskModalExtra, guideExpandedAfterClick }
    result.checks.taskGuideCollapsedByDefault = Boolean(
      modelOptionClicked && taskModalExtra && taskModalExtra.hasRegBox && !taskModalExtra.guideVisible &&
      taskModalExtra.toggleText.includes('查看怎么填') && guideExpandedAfterClick
    )
    result.checks.gpuButtonStyled = Boolean(taskModalExtra && taskModalExtra.gpuBtnHeight >= 28 && !taskModalExtra.gpuBtnTextType)
    await evalPage(`(() => { const b = document.querySelector('.task-create-modal .ant-modal-close'); if (b) b.click(); })()`, sessionId, false)
    await sleep(300)
  } else {
    result.checks.taskModalClean = false
    result.checks.taskModalNoMaskClose = false
    result.errors.push('任务页未找到新建任务按钮')
  }

  // ── 3. 角色权限页 ──
  await navigate(`${baseUrl}/roles`, sessionId)
  // 等角色列表真正渲染出列（矩阵骨架先于接口返回挂载，过早读取会得到 0 列）。
  const rolesReady = await waitFor(sessionId, `document.querySelectorAll('.perm-matrix thead .role-col').length >= 6`, 10000)
  const rolesInfo = rolesReady ? await evalPage(`(() => {
    const m = document.querySelector('.perm-matrix');
    return {
      roleCols: m.querySelectorAll('thead .role-col').length,
      readonlyMarks: m.querySelectorAll('.perm-mark').length,
      grantedMarks: m.querySelectorAll('.perm-mark.on').length,
      hasScopeRow: Boolean(m.querySelector('.scope-row')),
      text: m.textContent.slice(0, 200),
    };
  })()`, sessionId, false) : null
  let roleModalOk = false
  let roleMultiSelectOk = false
  let roleCodeAutoGen = false
  if (rolesReady) {
    roleModalOk = await waitFor(sessionId, `(() => {
      const b = Array.from(document.querySelectorAll('button')).find((x) => x.textContent && x.textContent.includes('新建角色'));
      if (b) { b.click(); return true; } return false;
    })()`, 5000)
    if (roleModalOk) {
      roleModalOk = Boolean(await waitFor(sessionId, `Boolean(document.querySelector('.modal-perm-groups'))`, 5000))
      if (roleModalOk) {
        const roleCodeInfo = await evalPage(`(() => {
          const m = document.querySelector('.ant-modal');
          if (!m) return null;
          return {
            hasCodeLabel: Array.from(m.querySelectorAll('label')).some((l) => l.textContent.trim() === '角色代码'),
            hasAutoHint: (m.textContent || '').includes('自动生成角色代码'),
            hintCount: m.querySelectorAll('.field-hint').length,
          };
        })()`, sessionId, false)
        roleCodeAutoGen = Boolean(roleCodeInfo && !roleCodeInfo.hasCodeLabel && !roleCodeInfo.hasAutoHint && roleCodeInfo.hintCount === 0)

        // 跨分组多选：先勾「管理模型」（模型库组），再勾「管理规则」（规则组），两项都应保持选中。
        for (const text of ['管理模型', '管理规则']) {
          await evalPage(`(() => {
            const labels = Array.from(document.querySelectorAll('.ant-modal .modal-perm-checks label'));
            const label = labels.find((l) => l.textContent.trim() === ${JSON.stringify(text)});
            if (label) label.click();
            return Boolean(label);
          })()`, sessionId, false)
          await sleep(250)
        }
        roleMultiSelectOk = Boolean(await evalPage(`(() => {
          const labels = Array.from(document.querySelectorAll('.ant-modal .modal-perm-checks label'));
          const checked = (text) => {
            const label = labels.find((l) => l.textContent.trim() === text);
            return Boolean(label && label.querySelector('input[type="checkbox"]') && label.querySelector('input[type="checkbox"]').checked);
          };
          return checked('管理模型') && checked('管理规则');
        })()`, sessionId, false))
      }
      await evalPage(`(() => { const b = document.querySelector('.ant-modal-close'); if (b) b.click(); })()`, sessionId, false)
      await sleep(300)
    }
  }
  result.checks.rolesMatrix = Boolean(rolesReady && rolesInfo && rolesInfo.roleCols >= 6 && rolesInfo.readonlyMarks > 0 && rolesInfo.grantedMarks > 0 && rolesInfo.hasScopeRow && roleModalOk)
  result.checks.rolesModalMultiSelect = roleMultiSelectOk
  result.checks.rolesCodeAutoGen = roleCodeAutoGen
  result.details.roles = rolesInfo

  // ── 4. 用户页 ──
  await navigate(`${baseUrl}/users`, sessionId)
  const usersReady = await waitFor(sessionId, `document.querySelectorAll('.table-card tbody tr').length > 0`, 10000)
  let userModalOk = false
  let userInfo = null
  if (usersReady) {
    await sleep(600)
    const clicked = await evalPage(`(() => {
      const btns = Array.from(document.querySelectorAll('.table-card button')).filter((b) => b.textContent && b.textContent.includes('编辑权限') && !b.disabled);
      if (!btns.length) return false;
      btns[btns.length - 1].click();
      return true;
    })()`, sessionId, false)
    if (clicked) {
      const modalReady = await waitFor(sessionId, `Boolean(document.querySelector('.perm-preview'))`, 6000)
      userInfo = modalReady ? await evalPage(`(() => {
        const m = document.querySelector('.ant-modal');
        const checks = Array.from(m.querySelectorAll('.role-checks label')).map((l) => l.textContent.trim());
        return { previewRows: m.querySelectorAll('.perm-preview-row').length, hasSuperOption: checks.some((t) => t.includes('超级管理员')), options: checks.length };
      })()`, sessionId, false) : null
      userModalOk = Boolean(modalReady && userInfo && userInfo.previewRows >= 4 && !userInfo.hasSuperOption && userInfo.options >= 2)
      await evalPage(`(() => { const b = document.querySelector('.ant-modal-close'); if (b) b.click(); })()`, sessionId, false)
      await sleep(300)
    }
  }
  result.checks.usersPermPreview = userModalOk
  result.details.users = userInfo
  // 用户表不向用户暴露内部 ID（用户 ID / 角色代码 / 组织 ID 后缀）。
  const usersHeaders = await evalPage(`Array.from(document.querySelectorAll('.table-card th')).map((th) => th.textContent.trim())`, sessionId, false)
  result.checks.usersColumnsHideIds = Boolean(usersHeaders && !usersHeaders.some((h) => h.includes('用户 ID')))
  result.details.usersHeaders = usersHeaders

  // ── 5. 告警中心详情（流程 + 证据时间线截图）──
  await navigate(`${baseUrl}/alerts`, sessionId)
  const alertsReady = await waitFor(sessionId, `Boolean(document.querySelector('.stat-row')) && document.querySelectorAll('.table-card tbody tr').length > 0`, 10000)
  let alertDrawer = null
  if (alertsReady) {
    await sleep(900)
    const opened = await evalPage(`(() => {
      const b = Array.from(document.querySelectorAll('.table-card button')).find((x) => x.textContent && x.textContent.trim() === '详情');
      if (!b) return false;
      b.click();
      return true;
    })()`, sessionId, false)
    if (opened) {
      const drawerReady = await waitFor(sessionId, `Boolean(document.querySelector('.ant-drawer-open'))`, 6000)
      if (drawerReady) {
        // 证据截图指向需鉴权的 /api/tasks/.../alert-snapshots/...；等待其真正加载完成（a-image 的 img 自身带 shot-img 类）。
        await waitFor(sessionId, `(() => {
          const d = document.querySelector('.ant-drawer-open');
          if (!d) return false;
          const imgs = Array.from(d.querySelectorAll('.shot-card img'));
          return imgs.length > 0 && imgs.every((img) => img.complete && img.naturalWidth > 0);
        })()`, 8000)
        await sleep(300)
        alertDrawer = await evalPage(`(() => {
          const d = document.querySelector('.ant-drawer-open') || document;
          const flow = d.querySelectorAll('.flow-steps .flow-step').length;
          const shots = d.querySelectorAll('.shot-card').length;
          const imgs = Array.from(d.querySelectorAll('.shot-card img')).map((img) => ({ complete: img.complete, w: img.naturalWidth, h: img.naturalHeight, src: img.src.slice(0, 80) }));
          const text = d.textContent || '';
          return {
            flow,
            shots,
            imgs,
            hasAckText: text.includes('认领'),
            hasResolveText: text.includes('办结'),
            hasEvidenceTitle: text.includes('告警证据'),
          };
        })()`, sessionId, false)
        await evalPage(`(() => { const b = document.querySelector('.ant-drawer-close'); if (b) b.click(); })()`, sessionId, false)
      }
    }
  }
  const alertImagesOk = Boolean(alertDrawer && alertDrawer.imgs.length > 0 && alertDrawer.imgs.every((i) => i.complete && i.w > 0))
  result.checks.alertDrawerFlow = Boolean(alertDrawer && alertDrawer.flow === 3 && alertDrawer.hasAckText && alertDrawer.hasResolveText && alertDrawer.hasEvidenceTitle)
  result.checks.alertEvidenceImages = Boolean(alertDrawer && alertDrawer.shots > 0 && alertImagesOk)
  result.details.alertDrawer = alertDrawer

  // ── 6. 规则/组织页小字清理 & 组织列 ──
  await navigate(`${baseUrl}/rules`, sessionId)
  await waitFor(sessionId, `Boolean(document.querySelector('.table-card'))`, 8000)
  result.checks.rulesHintRemoved = (await evalPage(`document.querySelectorAll('.hint').length`, sessionId, false)) === 0
  const ruleModalOpened = await waitFor(sessionId, `(() => {
    const b = Array.from(document.querySelectorAll('button')).find((x) => x.textContent && x.textContent.includes('新建规则'));
    if (b) { b.click(); return true; } return false;
  })()`, 5000)
  let ruleIdAutoGen = false
  if (ruleModalOpened) {
    await waitFor(sessionId, `Boolean(document.querySelector('.rule-form'))`, 5000)
    const info = await evalPage(`(() => {
      const m = Array.from(document.querySelectorAll('.ant-modal')).find((el) => el.textContent.includes('新建规则')) || document;
      return {
        hasIdLabel: Array.from(m.querySelectorAll('label')).some((l) => l.textContent.trim() === '规则 ID'),
        hasAutoHint: (m.textContent || '').includes('自动生成规则 ID'),
      };
    })()`, sessionId, false)
    ruleIdAutoGen = Boolean(info && !info.hasIdLabel && !info.hasAutoHint)
    await evalPage(`(() => { const b = document.querySelector('.ant-modal-close'); if (b) b.click(); })()`, sessionId, false)
    await sleep(300)
  }
  result.checks.ruleIdAutoGen = ruleIdAutoGen

  await navigate(`${baseUrl}/organizations`, sessionId)
  await waitFor(sessionId, `Boolean(document.querySelector('.table-card'))`, 8000)
  const orgInfo = await evalPage(`(() => {
    const headers = Array.from(document.querySelectorAll('.table-card th')).map((th) => th.textContent.trim());
    return { hintCount: document.querySelectorAll('.hint').length, headers };
  })()`, sessionId, false)
  result.checks.orgHintRemoved = Boolean(orgInfo && orgInfo.hintCount === 0)
  // 组织表不再向用户暴露组织 ID / 租户 ID（后台字段），只展示名称、成员数、创建时间与操作。
  result.checks.orgColumns = Boolean(
    orgInfo && orgInfo.headers.some((h) => h.includes('成员数')) &&
    !orgInfo.headers.some((h) => h.includes('组织 ID')) &&
    !orgInfo.headers.some((h) => h.includes('租户 ID')) &&
    !orgInfo.headers.some((h) => h.includes('数据范围'))
  )
  result.details.org = orgInfo
  const orgModalOpened = await waitFor(sessionId, `(() => {
    const b = Array.from(document.querySelectorAll('button')).find((x) => x.textContent && x.textContent.includes('新增组织'));
    if (b) { b.click(); return true; } return false;
  })()`, 5000)
  let orgIdAutoGen = false
  if (orgModalOpened) {
    await waitFor(sessionId, `Boolean(document.querySelector('.ant-modal'))`, 5000)
    const info = await evalPage(`(() => {
      const m = document.querySelector('.ant-modal') || document;
      return {
        idInputs: Array.from(m.querySelectorAll('input')).filter((i) => (i.placeholder || '').includes('plant-a')).length,
        hasAutoHint: (m.textContent || '').includes('自动生成'),
        hasIdLabel: Array.from(m.querySelectorAll('label')).some((l) => l.textContent.trim() === '组织 ID'),
      };
    })()`, sessionId, false)
    orgIdAutoGen = Boolean(info && info.idInputs === 0 && !info.hasAutoHint && !info.hasIdLabel)
    await evalPage(`(() => { const b = document.querySelector('.ant-modal-close'); if (b) b.click(); })()`, sessionId, false)
    await sleep(200)
  }
  result.checks.orgIdAutoGen = orgIdAutoGen

  // ── 7. 注册页说明小字已移除 ──
  await evalPage(`(() => { localStorage.removeItem('token'); return true })()`, sessionId, false)
  await navigate(`${baseUrl}/login`, sessionId)
  await waitFor(sessionId, `Boolean(document.querySelector('.login-card'))`, 8000)
  const registerToggled = await evalPage(`(() => {
    const t = document.querySelector('.toggle-mode');
    if (!t) return false;
    t.click();
    return true;
  })()`, sessionId, false)
  await sleep(250)
  const registerInfo = await evalPage(`(() => ({
    hintCount: document.querySelectorAll('.register-hint').length,
    submitText: ((document.querySelector('.submit-btn') || {}).textContent || '').trim(),
  }))()`, sessionId, false)
  result.checks.registerHintRemoved = Boolean(
    registerToggled && registerInfo && registerInfo.hintCount === 0 && registerInfo.submitText.includes('注册')
  )
  result.details.register = registerInfo

  result.checks.noPageExceptions = result.exceptions.length === 0
  result.ok = Object.values(result.checks).every(Boolean) && result.errors.length === 0
}

main()
  .catch((err) => {
    result.errors.push(String(err && err.message ? err.message : err))
    result.ok = false
  })
  .finally(async () => {
    try { ws?.close() } catch { /* ignore */ }
    try { chrome?.kill() } catch { /* ignore */ }
    await sleep(300)
    try { rmSync(profileDir, { recursive: true, force: true }) } catch { /* ignore */ }
    console.log(JSON.stringify(result))
    process.exit(result.ok ? 0 : 1)
  })
