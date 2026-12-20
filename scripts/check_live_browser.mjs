#!/usr/bin/env node
/**
 * 真浏览器验收：Chrome headless + CDP 打开监控看板，确认：
 * 1) 实时画面走低延迟 MSE 通道（video.src 为 blob:，不是 HLS 地址）；
 * 2) 视频真正在播放（currentTime 前进、readyState>=3、有画面尺寸）；
 * 3) 前端按媒体时钟叠加的检测框真的画到了 canvas 上（非全透明像素 > 0）。
 *
 * 用法: node scripts/check_live_browser.mjs <baseUrl> <token> [chromePath]
 * 输出: 单行 JSON；退出码 0 = 通过（找不到 Chrome 时 ok=true, skipped=true）。
 */
import { spawn } from 'node:child_process'
import { existsSync, mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const [, , baseUrlArg, token, chromeArg] = process.argv
if (!baseUrlArg || !token) {
  console.error('usage: check_live_browser.mjs <baseUrl> <token> [chromePath]')
  process.exit(2)
}
const baseUrl = baseUrlArg.replace(/\/$/, '')
const chromeCandidates = [
  chromeArg,
  'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
  'C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe',
  'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe',
  '/usr/bin/google-chrome',
  '/usr/bin/chromium',
].filter(Boolean)
const chromePath = chromeCandidates.find((p) => existsSync(p))
const result = { ok: false, skipped: false, videos: [], canvasPixels: 0, timeAdvanced: 0, errors: [] }
if (!chromePath) {
  result.skipped = true
  result.ok = true
  console.log(JSON.stringify(result))
  process.exit(0)
}

const port = 9333 + Math.floor(Math.random() * 200)
const profileDir = mkdtempSync(join(tmpdir(), 'fg-cdp-'))
let chrome
let ws
let seq = 0
const pending = new Map()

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

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

async function main() {
  chrome = spawn(chromePath, [
    '--headless=new',
    '--disable-gpu',
    '--no-first-run',
    '--no-default-browser-check',
    '--mute-audio',
    '--autoplay-policy=no-user-gesture-required',
    '--window-size=1440,900',
    `--remote-debugging-port=${port}`,
    `--user-data-dir=${profileDir}`,
    'about:blank',
  ], { stdio: 'ignore' })

  // 等 DevTools 端口就绪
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

  // 登录并把 token 写入 localStorage（与前端登录后的状态一致），再进入监控看板。
  await send('Page.navigate', { url: `${baseUrl}/login` }, sessionId)
  await sleep(1200)
  const loginOk = await evalPage(`(async () => {
    const r = await fetch('/api/auth/login', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ username: 'fireadmin', password: 'fireadmin' })
    });
    const data = await r.json();
    if (!data.access_token) return false;
    localStorage.setItem('token', data.access_token);
    return true;
  })()`, sessionId)
  if (!loginOk) throw new Error('页面内登录失败')
  await send('Page.navigate', { url: `${baseUrl}/monitor` }, sessionId)

  // 等实时播放器进入播放状态（MSE blob 源）
  let snapshot = null
  let time1 = 0
  let advanced = 0
  for (let i = 0; i < 45; i++) {
    await sleep(500)
    snapshot = await evalPage(`(() => {
      const vids = Array.from(document.querySelectorAll('video')).map((v) => ({
        readyState: v.readyState, currentTime: v.currentTime, paused: v.paused,
        muted: v.muted, videoWidth: v.videoWidth, videoHeight: v.videoHeight,
        src: (v.currentSrc || v.src || '').slice(0, 40),
        buffered: v.buffered.length ? (v.buffered.end(v.buffered.length - 1) - v.buffered.start(0)) : 0,
      }));
      return { count: vids.length, vids };
    })()`, sessionId, false)
    const playing = snapshot.vids.find((v) => v.src.startsWith('blob:') && v.readyState >= 3 && v.currentTime > 0.3 && !v.paused)
    if (playing) {
      time1 = playing.currentTime
      break
    }
  }
  if (!snapshot) throw new Error('无法读取页面视频状态')
  result.videos = snapshot.vids
  const active = snapshot.vids.find((v) => v.src.startsWith('blob:') && v.readyState >= 3 && v.currentTime > 0.3 && !v.paused)
  if (!active) throw new Error(`未发现低延迟 MSE 播放中的视频: ${JSON.stringify(snapshot.vids)}`)

  // 观察 2 秒：currentTime 应前进约 2 秒（贴住直播边缘，不卡住）
  await sleep(2000)
  const after = await evalPage(`Array.from(document.querySelectorAll('video')).map(v => v.currentTime)`, sessionId, false)
  advanced = Math.max(0, (after[0] ?? 0) - time1)
  result.timeAdvanced = advanced

  // 轮询 canvas：叠加层应按媒体时钟把检测框画出来（存在非透明像素）
  let pixels = 0
  for (let i = 0; i < 40; i++) {
    pixels = await evalPage(`(() => {
      const c = document.querySelector('canvas.detection-canvas');
      if (!c || c.width === 0 || c.height === 0) return 0;
      const ctx = c.getContext('2d');
      if (!ctx) return 0;
      const data = ctx.getImageData(0, 0, c.width, c.height).data;
      let n = 0;
      for (let i = 3; i < data.length; i += 4) { if (data[i] > 0) n++; }
      return n;
    })()`, sessionId, false)
    if (pixels > 0) break
    await sleep(500)
  }
  result.canvasPixels = pixels

  const checks = {
    usesLowLatencyMse: active.src.startsWith('blob:'),
    videoPlaying: active.readyState >= 3 && advanced >= 1.0 && advanced <= 3.5,
    hasVideoSize: active.videoWidth > 0 && active.videoHeight > 0,
    overlayDrawn: pixels > 0,
  }
  result.checks = checks
  result.ok = Object.values(checks).every(Boolean)
}

main()
  .catch((err) => {
    result.errors.push(String(err && err.message ? err.message : err))
  })
  .finally(async () => {
    try { ws?.close() } catch { /* ignore */ }
    try { chrome?.kill() } catch { /* ignore */ }
    await sleep(300)
    try { rmSync(profileDir, { recursive: true, force: true }) } catch { /* ignore */ }
    console.log(JSON.stringify(result))
    process.exit(result.ok ? 0 : 1)
  })
