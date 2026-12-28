// WebSocket、WebAssembly (RFB の状態機械) と OffscreenCanvas を受け持つ Worker。
// メインスレッドとは postMessage でやり取りする。
'use strict';

let wasm = null;
let socket = null;
let canvas = null;
let context = null;
let closed = false;
let drawPending = false;
let tickTimer = 0;
let statsTimer = 0;
let probeTimer = 0;
const PROBE_TIMEOUT = 5000;
const decoder = new TextDecoder();
const encoder = new TextEncoder();

async function load() {
  if (wasm) return;
  const response = fetch('ruvnc_web.wasm', { cache: 'no-cache' });
  const { instance } = await WebAssembly.instantiateStreaming(response, {});
  wasm = instance.exports;
}

function view(pointer, length) {
  return new Uint8Array(wasm.memory.buffer, pointer, length);
}

function write(bytes) {
  const pointer = wasm.inbox(bytes.length);
  view(pointer, bytes.length).set(bytes);
}

function text() {
  return decoder.decode(view(wasm.text_ptr(), wasm.text_len()).slice());
}

function flush() {
  const length = wasm.output_len();
  if (length && socket && socket.readyState === WebSocket.OPEN) {
    socket.send(view(wasm.output_ptr(), length).slice());
  }
  wasm.output_clear();
}

const MESSAGES = [
  [/authentication failed/i, 'パスワードが違います'],
  [/too many/i, '接続数が上限に達しています'],
];

/// 接続を終える。`lost` は通信が途切れたことによる終了で、つなぎ直せば続けられる見込みがある。
function finish(reason, lost = false) {
  if (closed) return;
  for (const [pattern, text] of MESSAGES) {
    if (pattern.test(reason)) reason = `${text} (${reason})`;
  }
  closed = true;
  if (socket) {
    socket.onclose = null;
    socket.close();
  }
  socket = null;
  clearTimeout(tickTimer);
  clearInterval(statsTimer);
  clearTimeout(probeTimer);
  if (wasm) wasm.close();
  postMessage({ type: 'closed', reason, lost });
}

function resize() {
  canvas.width = wasm.width();
  canvas.height = wasm.height();
  context.fillStyle = '#000';
  context.fillRect(0, 0, canvas.width, canvas.height);
}

function draw() {
  drawPending = false;
  if (!wasm || closed) return;
  // 描画の時間を、回線の待ち時間に数えない。
  wasm.busy(1, performance.now());
  paint();
  wasm.busy(0, performance.now());
}

function paint() {
  if (!wasm.take_region()) return;
  const [x, y, w, h] = [0, 1, 2, 3].map((index) => wasm.region(index));
  if (!w || !h) return;
  const pixels = new Uint8ClampedArray(wasm.memory.buffer, wasm.region_ptr(), w * h * 4);
  context.putImageData(new ImageData(pixels, w, h), x, y);
}

function scheduleDraw() {
  if (drawPending) return;
  drawPending = true;
  requestAnimationFrame(draw);
}

function events() {
  for (;;) {
    const kind = wasm.next_event();
    if (kind === 0) break;
    switch (kind) {
      case 1: // Connected
        resize();
        postMessage({ type: 'connected', width: wasm.width(), height: wasm.height(), name: text() });
        break;
      case 2: // Resized
        resize();
        postMessage({ type: 'resized', width: wasm.width(), height: wasm.height() });
        break;
      case 3: // Frame
        scheduleDraw();
        break;
      case 4: { // Cursor
        const [width, height, hotX, hotY] = [0, 1, 2, 3].map((index) => wasm.cursor(index));
        const rgba = width && height ? view(wasm.cursor_ptr(), width * height * 4).slice() : new Uint8Array(0);
        postMessage({ type: 'cursor', width, height, hotX, hotY, rgba }, [rgba.buffer]);
        break;
      }
      case 5:
        postMessage({ type: 'bell' });
        break;
      case 6:
        postMessage({ type: 'clipboard', text: text().replace(/\r\n/g, '\n') });
        break;
      case 7: {
        const names = text();
        postMessage({ type: 'desktops', names: names ? names.split('\n') : [], current: wasm.desktop_current() });
        break;
      }
      case 8:
        stats();
        break;
    }
  }
}

function stats() {
  postMessage({ type: 'stats', kbps: wasm.link_kbps(), rate: wasm.paced_rate(), quality: wasm.quality() });
}

// 回線が細いときは、次の更新の要求を回線に収まる時刻まで待たせる。その時刻に送る。
function scheduleTick() {
  clearTimeout(tickTimer);
  const wait = wasm.tick(performance.now());
  if (wait >= 0) tickTimer = setTimeout(() => { if (!closed) pump(); }, Math.ceil(wait));
}

function pump() {
  events();
  scheduleDraw();
  scheduleTick();
  flush();
}

async function open(message) {
  closed = false;
  canvas = message.canvas;
  context = canvas.getContext('2d', { alpha: false });
  try {
    await load();
  } catch (error) {
    finish(`WebAssembly を読み込めません: ${error}`, true);
    return;
  }
  const password = encoder.encode(message.password);
  write(password);
  if (wasm.open(password.length, message.quality, message.adaptive ? 1 : 0) < 0) {
    finish(text());
    return;
  }
  postMessage({ type: 'status', text: '接続しています…' });
  socket = new WebSocket(message.url);
  socket.binaryType = 'arraybuffer';
  socket.onmessage = (event) => {
    if (closed) return;
    clearTimeout(probeTimer);
    const bytes = new Uint8Array(event.data);
    write(bytes);
    let result = wasm.receive(bytes.length, performance.now());
    while (result > 0) {
      // 次の更新の要求を、この更新の復号より先に送る。
      flush();
      result = wasm.receive(0, performance.now());
    }
    const error = result < 0 ? text() : null;
    pump();
    wasm.busy(0, performance.now());
    if (error) finish(error);
  };
  statsTimer = setInterval(() => { if (!closed) stats(); }, 2000);
  socket.onclose = (event) => {
    finish(event.code === 1000 || event.code === 1005 ? '接続が閉じられました' : `接続が切れました (${event.code})`, true);
  };
  socket.onerror = () => {
    finish('サーバーに接続できません。VPN または SSH のトンネルを確認してください。', true);
  };
}

onmessage = (event) => {
  const message = event.data;
  if (message.type === 'open') {
    open(message);
    return;
  }
  if (!wasm || closed) return;
  switch (message.type) {
    case 'pointer':
      wasm.pointer(message.x, message.y, message.buttons);
      break;
    case 'key':
      wasm.key(message.keysym, message.down ? 1 : 0);
      break;
    case 'keys':
      for (const [keysym, down] of message.keys) wasm.key(keysym, down ? 1 : 0);
      break;
    case 'quality':
      wasm.set_quality(message.quality, message.adaptive ? 1 : 0);
      stats();
      break;
    case 'desktop':
      wasm.switch_desktop(message.index);
      break;
    case 'refresh':
      wasm.request_full_update();
      break;
    case 'probe': // 裏に回っていた間に、気付かないまま接続が切れていないかを確かめる。
      wasm.request_full_update();
      clearTimeout(probeTimer);
      probeTimer = setTimeout(() => finish('サーバーの応答がありません', true), PROBE_TIMEOUT);
      break;
    case 'clipboard': {
      const bytes = encoder.encode(message.text);
      write(bytes);
      const ok = wasm.cut_text(bytes.length) === 1;
      // 送れなかったときに貼り付けると、相手の古い内容が入ってしまう。
      if (ok) for (const [keysym, down] of message.keys) wasm.key(keysym, down ? 1 : 0);
      postMessage({ type: 'clipboardSent', ok, pasted: message.keys.length > 0 });
      break;
    }
    case 'close':
      finish('切断しました');
      return;
  }
  flush();
};
