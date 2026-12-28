// ruVNC Web クライアントの画面と入力。RFB と描画は worker.js が受け持つ。
'use strict';

const $ = (id) => document.getElementById(id);
const LEFT = 1;
const RIGHT = 4;
const WHEEL_UP = 8;
const WHEEL_DOWN = 16;
const TAP_MOVE = 10;
const LONG_PRESS = 500;
const SCROLL_STEP = 28;
const RETRY_DELAYS = [0, 1000, 2000, 4000, 8000, 8000, 8000]; // ミリ秒
const CONNECT_TIMEOUT = 10000;
const STABLE_TIME = 10000;

const KEYSYMS = {
  Backspace: 0xff08, Tab: 0xff09, Enter: 0xff0d, Escape: 0xff1b, Delete: 0xffff,
  Home: 0xff50, ArrowLeft: 0xff51, ArrowUp: 0xff52, ArrowRight: 0xff53, ArrowDown: 0xff54,
  PageUp: 0xff55, PageDown: 0xff56, End: 0xff57, Insert: 0xff63, ContextMenu: 0xff67,
  Shift: 0xffe1, Control: 0xffe3, CapsLock: 0xffe5, Alt: 0xffe9, Meta: 0xffeb, OS: 0xffeb,
  AltGraph: 0xfe03,
};
for (let n = 1; n <= 12; n++) KEYSYMS[`F${n}`] = 0xffbe + n - 1;
const MODIFIERS = { ctrl: 0xffe3, alt: 0xffe9, shift: 0xffe1 };
const BUTTON_KEYS = {
  win: 0xffeb, esc: 0xff1b, tab: 0xff09, left: 0xff51, up: 0xff52, right: 0xff53,
  down: 0xff54, bs: 0xff08, del: 0xffff,
};

const view = { width: 0, height: 0, scale: 1, x: 0, y: 0 };
const cursor = { x: 0, y: 0, hotX: 0, hotY: 0, width: 0, height: 0 };
let worker = null;
let ready = false; // 接続が済み、入力を送れる
let nextScreen = null; // 接続が済んだら表示する canvas
let session = null; // 再接続に使う情報
let retryTimer = 0;
let connectTimer = 0;
let mode = localStorage.getItem('mode') || 'touch';
let buttons = 0;
let remoteText = null;
let desktopList = { names: [], current: -1 };
const sticky = { ctrl: false, alt: false, shift: false };
const pressedKeys = new Map();

function keysymFor(character) {
  const code = character.codePointAt(0);
  if ((code >= 0x20 && code <= 0x7e) || (code >= 0xa0 && code <= 0xff)) return code;
  if (code === 0x0a || code === 0x0d) return 0xff0d;
  return 0x01000000 + code;
}

function send(message) {
  if (ready) worker.postMessage(message);
}

function toast(text, ms = 2500) {
  const element = $('toast');
  element.textContent = text;
  element.hidden = false;
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => { element.hidden = true; }, ms);
}

// ---- 表示位置と拡大 ----

function fitScale() {
  const stage = $('stage').getBoundingClientRect();
  return Math.min(stage.width / view.width, stage.height / view.height) || 1;
}

function clampView() {
  const stage = $('stage').getBoundingClientRect();
  const fit = fitScale();
  view.scale = Math.min(Math.max(view.scale, fit), Math.max(fit * 8, 4));
  const width = view.width * view.scale;
  const height = view.height * view.scale;
  view.x = width <= stage.width ? (stage.width - width) / 2 : Math.min(0, Math.max(stage.width - width, view.x));
  view.y = height <= stage.height ? (stage.height - height) / 2 : Math.min(0, Math.max(stage.height - height, view.y));
}

function applyView() {
  clampView();
  $('screen').style.transform = `translate(${view.x}px, ${view.y}px) scale(${view.scale})`;
  placeCursor();
}

function fit() {
  view.scale = fitScale();
  applyView();
}

function placeCursor() {
  const element = $('cursor');
  const x = view.x + (cursor.x - cursor.hotX) * view.scale;
  const y = view.y + (cursor.y - cursor.hotY) * view.scale;
  element.style.transform = `translate(${x}px, ${y}px) scale(${view.scale})`;
}

/// 画面上の位置 (CSS ピクセル) を相手の画面の座標にする。
function remote(clientX, clientY) {
  const stage = $('stage').getBoundingClientRect();
  return {
    x: Math.round(Math.min(Math.max((clientX - stage.left - view.x) / view.scale, 0), view.width - 1)),
    y: Math.round(Math.min(Math.max((clientY - stage.top - view.y) / view.scale, 0), view.height - 1)),
  };
}

/// トラックパッド操作でカーソルが見える範囲から出たら、表示をずらす。
function followCursor() {
  const stage = $('stage').getBoundingClientRect();
  const margin = 40;
  const x = view.x + cursor.x * view.scale;
  const y = view.y + cursor.y * view.scale;
  if (x < margin) view.x += margin - x;
  if (x > stage.width - margin) view.x -= x - (stage.width - margin);
  if (y < margin) view.y += margin - y;
  if (y > stage.height - margin) view.y -= y - (stage.height - margin);
}

// ---- マウス操作の送信 ----

function movePointer(x, y, exact = null) {
  cursor.x = x;
  cursor.y = y;
  // トラックパッドの小さな動きを積み上げるため、丸める前の位置を残す。
  cursor.exact = exact;
  if (mode === 'trackpad') followCursor();
  applyView();
  send({ type: 'pointer', x, y, buttons });
}

function setButtons(mask) {
  buttons = mask;
  send({ type: 'pointer', x: cursor.x, y: cursor.y, buttons });
}

function click(mask) {
  setButtons(buttons | mask);
  setButtons(buttons & ~mask);
}

function wheel(mask, count) {
  for (let i = 0; i < count; i++) click(mask);
}

// ---- タッチ操作 ----

const touches = new Map();
let gesture = null;

function startSingle(event) {
  const point = { x: event.clientX, y: event.clientY };
  gesture = {
    kind: 'single', start: point, last: point, moved: false, done: false, dragging: false,
    time: performance.now(),
  };
  if (mode === 'touch') {
    const position = remote(point.x, point.y);
    cursor.x = position.x;
    cursor.y = position.y;
    applyView();
  }
  gesture.timer = setTimeout(() => {
    if (!gesture || gesture.kind !== 'single' || gesture.moved) return;
    if (navigator.vibrate) navigator.vibrate(15);
    if (mode === 'touch') {
      // 長押しは右クリック。
      movePointer(cursor.x, cursor.y);
      click(RIGHT);
      gesture.done = true;
    } else {
      // トラックパッドでは長押しの後に動かすとドラッグ。
      gesture.dragging = true;
      setButtons(buttons | LEFT);
    }
  }, LONG_PRESS);
}

function moveSingle(event) {
  const point = { x: event.clientX, y: event.clientY };
  const distance = Math.hypot(point.x - gesture.start.x, point.y - gesture.start.y);
  if (!gesture.moved && distance < TAP_MOVE) return;
  if (!gesture.moved) {
    gesture.moved = true;
    if (!gesture.dragging) clearTimeout(gesture.timer);
    if (mode === 'touch' && !gesture.done) {
      // 触れた位置から左ボタンでドラッグする。
      const start = remote(gesture.start.x, gesture.start.y);
      movePointer(start.x, start.y);
      gesture.dragging = true;
      setButtons(buttons | LEFT);
    }
  }
  if (gesture.done) return;
  if (mode === 'touch') {
    const position = remote(point.x, point.y);
    movePointer(position.x, position.y);
  } else {
    const speed = 1.6 / view.scale;
    const base = cursor.exact ?? cursor;
    const x = Math.min(Math.max(base.x + (point.x - gesture.last.x) * speed, 0), view.width - 1);
    const y = Math.min(Math.max(base.y + (point.y - gesture.last.y) * speed, 0), view.height - 1);
    movePointer(Math.round(x), Math.round(y), { x, y });
  }
  gesture.last = point;
}

function endSingle() {
  clearTimeout(gesture.timer);
  if (gesture.dragging) {
    setButtons(buttons & ~LEFT);
  } else if (!gesture.moved && !gesture.done) {
    if (mode === 'touch') movePointer(cursor.x, cursor.y);
    click(LEFT);
  }
}

function pair() {
  const [a, b] = [...touches.values()];
  return {
    distance: Math.hypot(a.x - b.x, a.y - b.y),
    middle: { x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 },
  };
}

function startPair() {
  if (gesture && gesture.kind === 'single') {
    clearTimeout(gesture.timer);
    if (gesture.dragging) setButtons(buttons & ~LEFT);
  }
  const { distance, middle } = pair();
  const stage = $('stage').getBoundingClientRect();
  gesture = {
    kind: 'pair', decided: null, distance, middle, scale: view.scale,
    anchor: { x: (middle.x - stage.left - view.x) / view.scale, y: (middle.y - stage.top - view.y) / view.scale },
    scrolled: 0, time: performance.now(),
  };
}

function movePair() {
  const { distance, middle } = pair();
  if (!gesture.decided) {
    if (Math.abs(distance - gesture.distance) > 24) gesture.decided = 'zoom';
    else if (Math.hypot(middle.x - gesture.middle.x, middle.y - gesture.middle.y) > 12) gesture.decided = 'scroll';
    else return;
  }
  if (gesture.decided === 'zoom') {
    // 2 本指の中点の下にある位置を保ったまま拡大と移動をする。
    const stage = $('stage').getBoundingClientRect();
    view.scale = gesture.scale * distance / gesture.distance;
    clampView();
    view.x = middle.x - stage.left - gesture.anchor.x * view.scale;
    view.y = middle.y - stage.top - gesture.anchor.y * view.scale;
    applyView();
  } else {
    // 指を上へ動かすと下へスクロールする。
    const total = Math.trunc((gesture.middle.y - middle.y) / SCROLL_STEP);
    const steps = total - gesture.scrolled;
    if (steps) {
      if (mode === 'touch') {
        const position = remote(gesture.middle.x, gesture.middle.y);
        movePointer(position.x, position.y);
      }
      wheel(steps > 0 ? WHEEL_DOWN : WHEEL_UP, Math.abs(steps));
      gesture.scrolled = total;
    }
  }
}

function endPair() {
  // 2 本指で軽く触れて離すと右クリック。
  if (!gesture.decided && performance.now() - gesture.time < 300) {
    if (mode === 'touch') {
      const position = remote(gesture.middle.x, gesture.middle.y);
      movePointer(position.x, position.y);
    }
    click(RIGHT);
  }
}

function onPointerDown(event) {
  // 画面の外で離したことも受け取る。
  $('stage').setPointerCapture(event.pointerId);
  if (event.pointerType === 'mouse') {
    onMouse(event);
    return;
  }
  event.preventDefault();
  touches.set(event.pointerId, { x: event.clientX, y: event.clientY });
  if (touches.size === 1) startSingle(event);
  else if (touches.size === 2) startPair();
}

function onPointerMove(event) {
  if (event.pointerType === 'mouse') {
    onMouse(event);
    return;
  }
  if (!touches.has(event.pointerId)) return;
  touches.set(event.pointerId, { x: event.clientX, y: event.clientY });
  if (!gesture) return;
  if (gesture.kind === 'single' && touches.size === 1) moveSingle(event);
  else if (gesture.kind === 'pair' && touches.size === 2) movePair();
}

function onPointerUp(event) {
  if (event.pointerType === 'mouse') {
    onMouse(event);
    return;
  }
  if (!touches.delete(event.pointerId)) return;
  if (gesture && gesture.kind === 'single' && touches.size === 0) {
    if (event.type === 'pointerup') endSingle();
    else if (gesture.dragging) setButtons(buttons & ~LEFT);
    gesture = null;
  } else if (gesture && gesture.kind === 'pair' && touches.size < 2) {
    if (event.type === 'pointerup') endPair();
    gesture = touches.size ? { kind: 'ignore' } : null;
  } else if (touches.size === 0) {
    gesture = null;
  }
}

// ---- マウス (Chromebook やデスクトップでの確認用) ----

function onMouse(event) {
  event.preventDefault();
  const position = remote(event.clientX, event.clientY);
  const mask = (event.buttons & 1 ? LEFT : 0) | (event.buttons & 2 ? RIGHT : 0) | (event.buttons & 4 ? 2 : 0);
  buttons = mask;
  movePointer(position.x, position.y);
}

let wheelRest = 0;

/// ホイールの移動量を目盛りの数 (下が正) にする。タッチパッドの細かい移動はためてから送る。
function wheelNotches(event) {
  const pixels = event.deltaY * (event.deltaMode === 1 ? 40 : event.deltaMode === 2 ? 800 : 1);
  if (Math.abs(pixels) >= 50) {
    wheelRest = 0;
    return Math.sign(pixels) * Math.max(1, Math.round(Math.abs(pixels) / 120));
  }
  if (pixels * wheelRest < 0) wheelRest = 0;
  wheelRest += pixels;
  const notches = Math.trunc(wheelRest / 100);
  wheelRest -= notches * 100;
  return notches;
}

function onWheel(event) {
  event.preventDefault();
  const notches = wheelNotches(event);
  if (!notches) return;
  const position = remote(event.clientX, event.clientY);
  movePointer(position.x, position.y);
  wheel(notches > 0 ? WHEEL_DOWN : WHEEL_UP, Math.abs(notches));
}

// ---- キーボード ----

/// ツールバーで選んだ修飾キー (と `always`) を掛けたキー列を作る。選択は解除する。
function chord(keys, always = []) {
  const active = Object.keys(sticky).filter((name) => sticky[name] || always.includes(name));
  const message = [];
  for (const name of active) message.push([MODIFIERS[name], true]);
  for (const keysym of keys) message.push([keysym, true], [keysym, false]);
  for (const name of active.reverse()) message.push([MODIFIERS[name], false]);
  for (const name of active) setSticky(name, false);
  return message;
}

function withModifiers(keys) {
  send({ type: 'keys', keys: chord(keys) });
}

function typeText(text) {
  if (text) withModifiers([...text].map(keysymFor));
}

function setSticky(name, on) {
  sticky[name] = on;
  document.querySelector(`[data-mod="${name}"]`).classList.toggle('on', on);
}

function onKeyDown(event) {
  // ソフトウェアキーボードと IME の入力は beforeinput と compositionend で受け取る。
  if (event.isComposing || event.keyCode === 229 || event.key === 'Unidentified') return;
  const named = KEYSYMS[event.key];
  const character = [...event.key].length === 1 ? event.key : null;
  if (named === undefined && !character) return;
  event.preventDefault();
  const keysym = named ?? keysymFor(character);
  if (Object.values(sticky).some(Boolean) && named === undefined) {
    withModifiers([keysym]);
    return;
  }
  pressedKeys.set(event.code || event.key, keysym);
  send({ type: 'key', keysym, down: true });
}

function onKeyUp(event) {
  const id = event.code || event.key;
  const keysym = pressedKeys.get(id);
  if (keysym === undefined) return;
  pressedKeys.delete(id);
  event.preventDefault();
  send({ type: 'key', keysym, down: false });
}

function onBeforeInput(event) {
  if (event.isComposing) return;
  switch (event.inputType) {
    case 'insertText':
    case 'insertReplacementText':
      event.preventDefault();
      typeText(event.data ?? '');
      break;
    case 'insertLineBreak':
    case 'insertParagraph':
      event.preventDefault();
      withModifiers([KEYSYMS.Enter]);
      break;
    case 'deleteContentBackward':
      event.preventDefault();
      withModifiers([KEYSYMS.Backspace]);
      break;
    case 'deleteContentForward':
      event.preventDefault();
      withModifiers([KEYSYMS.Delete]);
      break;
  }
}

function onCompositionEnd(event) {
  typeText(event.data);
  $('keys').value = '';
}

function releaseKeys() {
  for (const keysym of pressedKeys.values()) send({ type: 'key', keysym, down: false });
  pressedKeys.clear();
}

// ---- 接続 ----

function showViewer(on) {
  $('connect').hidden = on;
  $('viewer').hidden = !on;
}

function status(text, info = false) {
  $('status').textContent = text;
  $('status').classList.toggle('info', info);
}

function connect(event) {
  event.preventDefault();
  const password = $('password').value;
  if (!password) return;
  const quality = Number($('quality').value);
  const adaptive = $('adaptive').checked;
  localStorage.setItem('quality', String(quality));
  localStorage.setItem('adaptive', adaptive ? '1' : '0');
  $('menuQuality').value = String(quality);
  $('menuAdaptive').checked = adaptive;
  setMode($('mode').value);
  status('接続しています…', true);
  $('go').disabled = true;
  session = { password, connected: false, attempts: 0, since: 0 };
  start(quality, adaptive);
}

/// Worker を作って接続する。
function start(quality, adaptive) {
  // 転送済みの canvas は使い回せないため、接続ごとに作り直す。つながるまでは前の画面を残す。
  nextScreen = document.createElement('canvas');
  const offscreen = nextScreen.transferControlToOffscreen();
  const protocol = location.protocol === 'https:' ? 'wss:' : 'ws:';
  const current = new Worker('worker.js');
  worker = current;
  // 止めた Worker から遅れて届いたものは無視する。
  current.onmessage = (event) => { if (worker === current) onWorkerMessage(event); };
  // 通信できず worker.js を取得できないときは message がない。つなぎ直しの対象にする。
  current.onerror = (error) => {
    if (worker !== current) return;
    if (error.message) closed(`Worker のエラー: ${error.message}`);
    else lost('サーバーに接続できません。VPN または SSH のトンネルを確認してください。');
  };
  current.postMessage(
    { type: 'open', url: `${protocol}//${location.host}/ws`, password: session.password, quality, adaptive, canvas: offscreen },
    [offscreen],
  );
}

function stopWorker() {
  if (worker) worker.terminate();
  worker = null;
  ready = false;
  nextScreen = null;
  clearTimeout(retryTimer);
  clearTimeout(connectTimer);
  pressedKeys.clear();
  buttons = 0;
  touches.clear();
  gesture = null;
}

function closed(reason) {
  stopWorker();
  session = null;
  document.title = 'ruVNC';
  $('menu').hidden = true;
  closeComposer();
  $('toast').hidden = true;
  remoteText = null;
  $('copyButton').disabled = true;
  setDesktops({ names: [], current: -1 });
  showViewer(false);
  $('go').disabled = false;
  status(reason);
}

// ---- 再接続 ----
// スマートフォンのブラウザは、裏に回ったページの通信を止める。切れたら画面を残したまま、
// 表示中につなぎ直す。パスワードはこのページのメモリーだけに持ち、切断か断念で捨てる。

function lost(reason) {
  if (!session || !session.connected) {
    closed(reason);
    return;
  }
  // つながった直後に切れることを繰り返す場合は、回数を数え続けて断念する。
  if (session.since && performance.now() - session.since > STABLE_TIME) session.attempts = 0;
  session.since = 0;
  session.reason = reason;
  stopWorker();
  if (session.attempts >= RETRY_DELAYS.length) {
    closed(`再接続できませんでした。${reason}`);
    return;
  }
  toast('再接続しています…', 600000);
  if (document.hidden) return; // 表示されたときに onVisible がつなぎ直す。
  retryTimer = setTimeout(reconnect, RETRY_DELAYS[session.attempts]);
}

function reconnect() {
  clearTimeout(retryTimer);
  if (!session || worker || document.hidden) return;
  session.attempts++;
  connectTimer = setTimeout(() => lost('サーバーの応答がありません'), CONNECT_TIMEOUT);
  start(Number($('menuQuality').value), $('menuAdaptive').checked);
}

function onVisible() {
  if (document.hidden || !session || !session.connected) return;
  if (ready) {
    send({ type: 'probe' });
  } else if (!worker) {
    session.attempts = 0;
    reconnect();
  }
}

function onWorkerMessage(event) {
  const message = event.data;
  switch (message.type) {
    case 'status':
      status(message.text, true);
      break;
    case 'connected': {
      const again = session.connected;
      clearTimeout(connectTimer);
      session.connected = true;
      session.since = performance.now();
      ready = true;
      nextScreen.id = 'screen';
      $('screen').replaceWith(nextScreen);
      nextScreen = null;
      document.title = message.name ? `${message.name} - ruVNC` : 'ruVNC';
      $('password').value = '';
      showViewer(true);
      // つなぎ直したときは、拡大と表示位置を保つ。
      resized(message.width, message.height, !again);
      toast(again ? '再接続しました' : message.name || '接続しました');
      break;
    }
    case 'resized':
      resized(message.width, message.height, false);
      break;
    case 'cursor':
      setCursor(message);
      break;
    case 'clipboard':
      receivedText(message.text);
      break;
    case 'clipboardSent':
      toast(message.ok ? (message.pasted ? '相手に貼り付けました' : '相手のクリップボードに送りました') : '送れませんでした (大きすぎるか、相手が受け付けていません)');
      break;
    case 'desktops':
      setDesktops(message);
      break;
    case 'stats':
      showStats(message);
      break;
    case 'closed':
      if (message.lost) lost(message.reason);
      else closed(message.reason);
      break;
  }
}

function resized(width, height, first) {
  const same = !first && width === view.width && height === view.height;
  view.width = width;
  view.height = height;
  const screen = $('screen');
  screen.style.width = `${width}px`;
  screen.style.height = `${height}px`;
  if (first) {
    cursor.x = Math.round(width / 2);
    cursor.y = Math.round(height / 2);
  }
  if (same) applyView();
  else fit();
}

function setCursor({ width, height, hotX, hotY, rgba }) {
  const element = $('cursor');
  Object.assign(cursor, { width, height, hotX, hotY });
  if (!width || !height) {
    element.hidden = true;
    return;
  }
  element.hidden = false;
  element.width = width;
  element.height = height;
  element.style.width = `${width}px`;
  element.style.height = `${height}px`;
  element.getContext('2d').putImageData(new ImageData(new Uint8ClampedArray(rgba.buffer), width, height), 0, 0);
  placeCursor();
}

/// 相手のクリップボードが変わった。手元へコピーできればする。できなければメニューから行う。
function receivedText(text) {
  remoteText = text;
  $('copyButton').disabled = false;
  if (!navigator.clipboard || !document.hasFocus()) {
    toast('相手のクリップボードを受け取りました (≡ の「相手 → 手元」でコピー)');
    return;
  }
  navigator.clipboard.writeText(text)
    .then(() => toast('相手のクリップボードをコピーしました'))
    .catch(() => toast('相手のクリップボードを受け取りました (≡ の「相手 → 手元」でコピー)'));
}

/// テキストを相手のクリップボードに入れる。`paste` なら続けて Ctrl+V を送る。
function sendClipboard(text, paste) {
  send({ type: 'clipboard', text, keys: paste ? chord([keysymFor('v')], ['ctrl']) : [] });
}

/// 手元のクリップボードを送る。ブラウザが読み取りを許さなければ、入力欄に貼り付けてもらう。
/// (HTTPS でも localhost でもないページでは navigator.clipboard がない)
async function pasteToRemote(paste) {
  const kind = paste ? 'paste' : 'clipboard';
  if (!navigator.clipboard || !navigator.clipboard.readText) {
    openComposer(kind);
    return;
  }
  try {
    const text = await navigator.clipboard.readText();
    if (!text) {
      toast('手元のクリップボードにテキストがありません');
      return;
    }
    sendClipboard(text, paste);
  } catch {
    openComposer(kind);
  }
}

// ---- 音声・文章の入力欄 ----
// 音声入力は認識の途中で文字を何度も書き換えるため、見える欄で受けて、確定してから送る。

const COMPOSER = {
  type: ['キーボードのマイクで話すか、文章を入力してください', '相手に入力'],
  paste: ['下の欄を長押しして貼り付けてください', '相手に貼り付け'],
  clipboard: ['下の欄を長押しして貼り付けてください', '相手のクリップボードへ'],
};
let composerKind = 'type';

function openComposer(kind) {
  composerKind = kind;
  [$('composerHint').textContent, $('composerSend').textContent] = COMPOSER[kind];
  $('menu').hidden = true;
  $('composer').hidden = false;
  $('composerText').focus();
}

function closeComposer() {
  $('composerText').value = '';
  $('composer').hidden = true;
}

function sendComposer(text) {
  if (!text) return;
  if (!ready) {
    toast('接続していないため送れません');
    return;
  }
  if (composerKind === 'type') {
    send({ type: 'keys', keys: [...text].flatMap((c) => [[keysymFor(c), true], [keysymFor(c), false]]) });
    // 続けて話せるように、欄は開いたままにする。
    $('composerText').value = '';
    $('composerText').focus();
  } else {
    sendClipboard(text, composerKind === 'paste');
    closeComposer();
  }
}

function onComposerClick(event) {
  const button = event.target.closest('button');
  if (!button) return;
  if (button.dataset.action === 'close') {
    closeComposer();
    return;
  }
  // 変換や音声認識の途中なら、フォーカスを外して確定させてから読む。
  $('composerText').blur();
  sendComposer($('composerText').value);
}

function onComposerPaste(event) {
  if (composerKind === 'type') return;
  const text = event.clipboardData.getData('text/plain');
  if (!text) return;
  event.preventDefault();
  sendComposer(text.replace(/\r\n/g, '\n'));
}

async function copyFromRemote() {
  if (remoteText === null) return;
  try {
    await navigator.clipboard.writeText(remoteText);
    toast('手元のクリップボードにコピーしました');
  } catch {
    toast('クリップボードへの書き込みが許可されていません');
  }
}

function setDesktops({ names, current }) {
  desktopList = { names, current };
  const box = $('desktops');
  box.replaceChildren(...names.map((name, index) => {
    const button = document.createElement('button');
    button.textContent = name || `デスクトップ ${index + 1}`;
    button.dataset.desktop = String(index);
    button.classList.toggle('on', index === current);
    return button;
  }));
  // 切り替えには表示中のデスクトップが分かっている必要がある。
  $('desktopSection').hidden = names.length < 2 || current < 0;
}

function showStats({ kbps, rate, quality }) {
  const parts = [];
  parts.push(kbps >= 0 ? `回線 約 ${kbps >= 1000 ? `${(kbps / 1000).toFixed(1)} Mbit/s` : `${Math.round(kbps)} kbit/s`}` : '回線 測定中');
  parts.push(rate >= 0 ? `更新 ${rate.toFixed(1)} 回/秒に間引き` : '更新 間引きなし');
  parts.push(quality >= 0 ? `JPEG 画質 ${quality}` : '可逆');
  $('stats').textContent = parts.join(' / ');
}

function changeQuality() {
  const quality = Number($('menuQuality').value);
  const adaptive = $('menuAdaptive').checked;
  send({ type: 'quality', quality, adaptive });
}

function onMenu(event) {
  const button = event.target.closest('button');
  if (!button) return;
  if (button.dataset.desktop !== undefined) {
    send({ type: 'desktop', index: Number(button.dataset.desktop) });
    $('menu').hidden = true;
  } else if (button.dataset.action === 'paste') {
    pasteToRemote(false);
  } else if (button.dataset.action === 'copy') {
    copyFromRemote();
  } else if (button.dataset.action === 'menu') {
    $('menu').hidden = true;
  }
}

function setMode(value) {
  mode = value === 'trackpad' ? 'trackpad' : 'touch';
  localStorage.setItem('mode', mode);
  $('mode').value = mode;
  $('modeButton').textContent = mode === 'touch' ? 'タッチ' : 'パッド';
}

function onBar(event) {
  const button = event.target.closest('button');
  if (!button) return;
  event.preventDefault();
  const { action, mod, key } = button.dataset;
  if (mod) {
    setSticky(mod, !sticky[mod]);
  } else if (key) {
    withModifiers([BUTTON_KEYS[key]]);
  } else if (action === 'menu') {
    $('menu').hidden = !$('menu').hidden;
  } else if (action === 'keyboard') {
    const keys = $('keys');
    if (document.activeElement === keys) keys.blur();
    else keys.focus();
  } else if (action === 'voice') {
    if ($('composer').hidden || composerKind !== 'type') openComposer('type');
    else closeComposer();
  } else if (action === 'paste') {
    pasteToRemote(true);
  } else if (action === 'cad') {
    send({ type: 'keys', keys: [[0xffe3, true], [0xffe9, true], [0xffff, true], [0xffff, false], [0xffe9, false], [0xffe3, false]] });
  } else if (action === 'mode') {
    setMode(mode === 'touch' ? 'trackpad' : 'touch');
    toast(mode === 'touch' ? 'タッチ: 触れた位置をクリック' : 'トラックパッド: 指でカーソルを動かす');
  } else if (action === 'fit') {
    fit();
    send({ type: 'refresh' });
  } else if (action === 'disconnect') {
    if (ready) send({ type: 'close' });
    else closed('切断しました');
  }
}

function init() {
  $('target').textContent = location.host;
  $('quality').value = localStorage.getItem('quality') ?? '6';
  $('adaptive').checked = localStorage.getItem('adaptive') !== '0';
  $('menu').addEventListener('click', onMenu);
  $('menuQuality').addEventListener('change', changeQuality);
  $('menuAdaptive').addEventListener('change', changeQuality);
  setMode(mode);
  $('form').addEventListener('submit', connect);
  const stage = $('stage');
  stage.addEventListener('pointerdown', onPointerDown);
  stage.addEventListener('pointermove', onPointerMove);
  stage.addEventListener('pointerup', onPointerUp);
  stage.addEventListener('pointercancel', onPointerUp);
  stage.addEventListener('wheel', onWheel, { passive: false });
  stage.addEventListener('contextmenu', (event) => event.preventDefault());
  const keys = $('keys');
  keys.addEventListener('keydown', onKeyDown);
  keys.addEventListener('keyup', onKeyUp);
  keys.addEventListener('beforeinput', onBeforeInput);
  keys.addEventListener('compositionend', onCompositionEnd);
  keys.addEventListener('blur', releaseKeys);
  // Alt+Tab などで離れると、離したキーの通知は届かない。
  window.addEventListener('blur', releaseKeys);
  // ツールバーのボタンでキーボードのフォーカスを失わないようにする。
  $('bar').addEventListener('pointerdown', (event) => event.preventDefault());
  $('bar').addEventListener('click', onBar);
  $('composer').addEventListener('click', onComposerClick);
  $('composerText').addEventListener('paste', onComposerPaste);
  window.addEventListener('resize', () => { if (view.width) applyView(); });
  // 物理キーボードは、テキスト欄にフォーカスがなくても受け取る。
  document.addEventListener('keydown', (event) => {
    if (!$('viewer').hidden && document.activeElement !== keys && document.activeElement !== $('composerText')) onKeyDown(event);
  });
  document.addEventListener('keyup', (event) => {
    if (!$('viewer').hidden && document.activeElement !== keys) onKeyUp(event);
  });
  document.addEventListener('visibilitychange', onVisible);
  window.addEventListener('pageshow', onVisible);
  window.addEventListener('online', onVisible);
  if ('serviceWorker' in navigator) {
    navigator.serviceWorker.register('sw.js').catch(() => {});
  }
}

init();
