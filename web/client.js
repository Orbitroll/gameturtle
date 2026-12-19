'use strict';
// Browser client: game library, then the chosen game's video (hardware decode via WebCodecs straight to a canvas),
// its sound, and raw mouse + keyboard back to the PC.

const $ = id => document.getElementById(id);
const stage = $('stage'), screenEl = $('screen'), cursorEl = $('cursor'), hud = $('hud'), toast = $('toast');
const library = $('library'), gamesEl = $('games'), statusEl = $('status');
const pause = $('pause'), settingsPanel = $('settings');
const ctx2d = screenEl.getContext('2d', { alpha: false, desynchronized: true });
const cursorCtx = cursorEl.getContext('2d');

const CODECS = { h264: 'avc1.640034', hevc: 'hvc1.1.6.L153.B0', av1: 'av01.0.13M.08' };
const CODECS_HDR = { hevc: 'hvc1.2.4.L153.B0', av1: 'av01.0.13M.10' };   // 10-bit, for true HDR
const hdrScreen = $('hdrScreen');
let hdrWriter = null;

const settings = Object.assign({ codec: 'auto', fps: 60, bitrate: 20000, size: 0, adaptive: true, stats: false, volume: 100, hdr: true, screensOff: true },
  JSON.parse(localStorage.getItem('pfo') || '{}'));

let ws = null, decoder = null, streamCfg = null, waitingKey = true, failedConnects = 0;
let captured = false;
let decodeCap = +localStorage.getItem('pfoDecodeCap') || 0;                             // largest picture height this device's decoder managed, 0 = no limit known
let playing = null;                            // { id, name } once a game was chosen
let audioCtx = null, audioNode = null, audioRate = 48000;
let clockOffset = 0, bestRtt = Infinity, rtt = 0;
const pending = new Map();                     // frame timestamp -> { recv, cap, enc }
const view = { left: 0, top: 0, scale: 1 };
const cur = { x: 0, y: 0, hx: 0, hy: 0, visible: false, has: false };
const st = { frames: 0, decodeSum: 0, totalSum: 0, encSum: 0, host: null, repaired: 0, lost: 0 };
let lastSeq = -1;

function setStatus(text, err) { statusEl.textContent = text; statusEl.className = err ? 'status err' : 'status'; }
let attentionUntil = 0;                        // keep a message that asks the player to act on screen for a while
function showToast(text) { toast.textContent = text || ''; toast.style.display = text ? 'block' : 'none'; }

// ------------------------------------------------------------------ connection

// True HDR needs an HDR screen here, and a way to show HDR video frames (a <video> fed directly with decoded frames).
function wantHdr() {
  return settings.hdr && 'MediaStreamTrackGenerator' in window && matchMedia('(dynamic-range: high)').matches;
}

async function pickCodec() {
  if (settings.codec !== 'auto' && !badCodecs.has(settings.codec)) return settings.codec;
  const table = wantHdr() ? CODECS_HDR : CODECS;
  for (const id of ['av1', 'hevc', 'h264']) {
    if (!table[id] || badCodecs.has(id)) continue;
    try {
      const r = await VideoDecoder.isConfigSupported({ codec: table[id], hardwareAcceleration: 'prefer-hardware', optimizeForLatency: true });
      if (r.supported) return id;
    } catch { /* try the next one */ }
  }
  return ['h264', 'hevc', 'av1'].find(id => !badCodecs.has(id)) || 'h264';
}

// ------------------------------------------------------------------ no picture: recover without the player's help
// If no picture shows within a few seconds, first drop the UDP fast path, then try the next video format.
const badCodecs = new Set(JSON.parse(localStorage.getItem('pfoBadFormats') || '[]'));   // formats this device failed to show
// iPad and iPhone browsers: their UDP path delivered a broken, frozen picture (seen 2026-12-18), so they use the WebSocket.
// Told by the device, not by what the browser can do: an iPad app that adds mouse capture is still an iPad.
// Any Apple browser engine counts (an iPad app may call itself a Mac): everything that is WebKit and not Chrome's own engine.
// The name a browser gives itself cannot be trusted (an iPad app called itself Chrome on a Mac, 2026-12-18), so it is
// also told by what only Apple's engine has: the touch-callout style (iPhone and iPad only) and gesture events.
const appleTouch = /iPad|iPhone|iPod/.test(navigator.userAgent)
  || (/AppleWebKit/.test(navigator.userAgent) && !/Chrome\/|Chromium\/|Edg\//.test(navigator.userAgent))
  || (window.CSS && CSS.supports && CSS.supports('-webkit-touch-callout', 'none'))
  || ('GestureEvent' in window);
// That iPad's decoder failed above 1080p, so these devices start limited to 1080p (a size picked in the settings still wins).
if (appleTouch && navigator.maxTouchPoints > 0 && !decodeCap) decodeCap = 1080;
// A device whose UDP path gave no picture skips it for a day instead of losing four seconds at every start.
const UDP_BLOCK_MS = 24 * 3600 * 1000;
let pictureTimer = 0, gotPicture = false, decoderErrors = 0;
let udpBlocked = appleTouch || Date.now() - (+localStorage.getItem('pfoNoUdp') || 0) < UDP_BLOCK_MS;
function blockUdp() { udpBlocked = true; localStorage.setItem('pfoNoUdp', String(Date.now())); }
const goodCodecs = new Set();                  // formats that showed a picture since the page was opened
let restarts = 0, errorTimes = [];

// Ask the PC to start the stream again from nothing, with the same format.
async function restartStream() {
  if (!playing) return;
  clearTimeout(pictureTimer);
  streamCfg = null;
  if (decoder && decoder.state !== 'closed') decoder.close();
  send(JSON.stringify({ t: 'play', id: playing.id, ...(await streamSettings()) }));
  pictureTimer = setTimeout(noPicture, 8000);
}

function watchForPicture() {
  clearTimeout(pictureTimer);
  gotPicture = false;
  pictureTimer = setTimeout(noPicture, 4000);
}

function noPicture() {
  if (!playing || gotPicture) return;
  if (wt && !decoderErrors) {
    report('no picture for 4 s over UDP: going back to the WebSocket');
    blockUdp();
    closeUdp();
    wakeStream();
    pictureTimer = setTimeout(noPicture, 4000);
    return;
  }
  // A format that already worked here is not given up after one silent spell: start the stream again first.
  if (streamCfg && goodCodecs.has(streamCfg.codec) && restarts < 2) {
    restarts++;
    report(`no picture with ${streamCfg.codec}, which worked before: starting the stream again`);
    restartStream();
    return;
  }
  tryNextCodec();
}

async function tryNextCodec() {
  if (!playing) return;
  if (!streamCfg) { pictureTimer = setTimeout(noPicture, 4000); return; }
  report(`no picture with ${streamCfg.codec}: trying another video format`);
  badCodecs.add(streamCfg.codec);
  // Remember it for next time only when the decoder itself reported failing; "no picture" alone can have other causes.
  if (decoderErrors) localStorage.setItem('pfoBadFormats', JSON.stringify([...badCodecs]));
  if (badCodecs.size >= 3) {
    badCodecs.clear();
    localStorage.removeItem('pfoBadFormats');
    leaveGame();
    setStatus('This browser could not show the picture. Try Chrome or Edge.', true);
    return;
  }
  decoderErrors = 0;
  streamCfg = null;
  if (decoder && decoder.state !== 'closed') decoder.close();
  send(JSON.stringify({ t: 'play', id: playing.id, ...(await streamSettings()) }));
  pictureTimer = setTimeout(noPicture, 8000);
}

async function streamSettings() {
  return { codec: await pickCodec(), fps: settings.fps, bitrate: settings.bitrate, height: settings.size || decodeCap, startBitrate: +localStorage.getItem('pfoLastBitrate') || 0, adaptive: settings.adaptive, hdr: wantHdr(), screensOff: settings.screensOff };
}

function connect() {
  if (!('VideoDecoder' in window)) {
    setStatus(window.isSecureContext ? 'This browser cannot decode the stream. Use a current Chrome, Edge, Firefox or Safari.'
      : 'The page must be opened over https.', true);
    return;
  }
  setStatus('Connecting…');
  ws = new WebSocket((location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws');
  ws.binaryType = 'arraybuffer';
  const socket = ws;
  ws.onopen = () => { failedConnects = 0; bestRtt = Infinity; unansweredPing = 0; };
  ws.onmessage = e => (typeof e.data === 'string' ? onText(JSON.parse(e.data)) : onBinary(e.data));
  ws.onclose = () => { if (ws === socket) connectionLost(); };
}

// The link dropped (sleep, network change, server restart). Reconnect, and go straight back into the game being played.
let lostWhy = '', taken = false;
function connectionLost() {
  const dead = ws;
  ws = null;
  closeUdp();
  if (dead) { dead.onclose = null; dead.onmessage = null; try { dead.close(); } catch { /* already gone */ } }
  if (document.pointerLockElement) document.exitPointerLock();
  if (taken) return;                           // in use elsewhere: wait for a click, or the two would throw each other out forever
  if (++failedConnects >= 4) { location.reload(); return; }   // session probably expired: back to sign-in
  if (playing) { rejoin = true; showToast('Connection lost. Reconnecting…'); }
  else { gamesEl.replaceChildren(); setStatus('Connection lost. Reconnecting…', true); }
  setTimeout(connect, 1200);
}

// The PC was opened from another tab or device. Only one can use it at a time, so this one stops until asked.
function takenElsewhere() {
  if (taken) return;
  taken = true;
  showToast('');
  const cover = document.createElement('div');
  cover.style.cssText = 'position:fixed;inset:0;z-index:1000;background:#0b0d12;color:#e8eaf0;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:18px;font:16px system-ui;text-align:center;padding:24px';
  const text = document.createElement('p');
  text.textContent = 'Your PC was opened in another tab or on another device. Only one can play at a time.';
  const here = document.createElement('button');
  here.className = 'primary';
  here.textContent = 'Play here instead';
  here.onclick = () => location.reload();
  cover.append(text, here);
  document.body.append(cover);
}

function send(data) { if (ws && ws.readyState === 1) ws.send(data); }

// Tells the PC's log what went wrong here, so a problem can be understood without seeing this screen.
function report(msg) {
  console.warn(msg);
  send(JSON.stringify({ t: 'log', m: String(msg).slice(0, 200) }));
}

// ------------------------------------------------------------------ UDP fast path
// Video, sound and mouse movement travel over UDP (WebTransport) when the browser and the certificate allow it.
// A lost packet is then repaired or skipped instead of stalling everything behind it. The WebSocket is the fallback.

let wt = null, wtOut = null;
const CHUNK = 1000, GROUP = 8;
const partial = new Map();                     // message id -> pieces received so far
let newestId = 0;

async function openUdp(token) {
  if (!('WebTransport' in window) || location.protocol !== 'https:') return;
  closeUdp();
  let t;
  try {
    t = new WebTransport(`https://${location.host}/wt`);
    await t.ready;
    const hello = await t.createBidirectionalStream();
    const writer = hello.writable.getWriter();
    await writer.write(new TextEncoder().encode(token));
    const { value } = await hello.readable.getReader().read();
    if (!value || value[0] !== 111) throw new Error('refused');   // "ok"
  } catch (e) {
    console.info('UDP fast path unavailable, using the WebSocket', e);
    try { t && t.close(); } catch { /* never opened */ }
    return;
  }
  wt = t;
  wtOut = t.datagrams.writable.getWriter();
  t.datagrams.incomingHighWaterMark = 2048;
  partial.clear();
  t.closed.catch(() => {}).finally(() => { if (wt === t) { wt = null; wtOut = null; wakeStream(); } });
  const reader = t.datagrams.readable.getReader();
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      onDatagram(value);
    }
  } catch { /* closed */ }
}

function closeUdp() {
  const t = wt;
  wt = null; wtOut = null;
  if (t) { try { t.close(); } catch { /* already closed */ } }
}

// Small, frequent messages (mouse movement, frame acknowledgements): UDP when up, else the WebSocket.
function sendFast(buffer) {
  if (wtOut) wtOut.write(new Uint8Array(buffer.slice(0))).catch(() => {});
  else send(buffer);
}

function onDatagram(d) {
  const kind = d[0];
  if (kind === 0) { onBinary(d.buffer.slice(d.byteOffset + 1, d.byteOffset + d.byteLength)); return; }
  if (d.byteLength < 13) return;
  const dv = new DataView(d.buffer, d.byteOffset, d.byteLength);
  const id = dv.getUint32(1, true), index = dv.getUint16(5, true), count = dv.getUint16(7, true), len = dv.getUint32(9, true);
  let m = partial.get(id);
  if (!m) {
    if (id + 64 < newestId) return;                              // far too late to matter
    m = { count, len, chunks: new Array(count), got: 0, parity: new Map() };
    partial.set(id, m);
    if (id > newestId) newestId = id;
    if (partial.size > 96) for (const k of partial.keys()) { if (k + 64 < newestId) partial.delete(k); }
  }
  const body = d.slice(13);                    // a copy: the browser may reuse the packet it handed over
  if (kind === 1) {
    if (index >= m.count || m.chunks[index]) return;
    m.chunks[index] = body;
    m.got++;
  } else if (kind === 2) {
    m.parity.set(index, body);
  } else return;
  if (m.got < m.count) repair(m, kind === 1 ? Math.floor(index / GROUP) : index);
  if (m.got === m.count) {
    partial.delete(id);
    const whole = new Uint8Array(m.len);
    for (let i = 0; i < m.count; i++) whole.set(m.chunks[i].subarray(0, Math.min(CHUNK, m.len - i * CHUNK)), i * CHUNK);
    onBinary(whole.buffer);
  }
}

// One repair packet per group is the XOR of that group's packets: it rebuilds any single missing one.
function repair(m, group) {
  const parity = m.parity.get(group);
  if (!parity) return;
  const first = group * GROUP, last = Math.min(first + GROUP, m.count);
  let missing = -1;
  for (let i = first; i < last; i++) {
    if (!m.chunks[i]) { if (missing >= 0) return; missing = i; }
  }
  if (missing < 0) return;
  const out = new Uint8Array(CHUNK);
  out.set(parity.subarray(0, CHUNK));
  for (let i = first; i < last; i++) {
    if (i === missing) continue;
    const c = m.chunks[i];
    for (let j = 0; j < c.length; j++) out[j] ^= c[j];
  }
  m.chunks[missing] = out;
  m.got++;
  st.repaired++;
}

let lastIdrAsk = 0;
function askKeyframe() {
  waitingKey = true;
  const now = performance.now();
  if (now - lastIdrAsk < 1000) return;         // a full frame is big: never ask for them in quick succession
  lastIdrAsk = now;
  send('{"t":"idr"}');
}

// Once a second: measure the round trip, and notice a connection that died without saying so.
let unansweredPing = 0, rejoin = false;
setInterval(() => {
  const now = performance.now();
  if (ws && ws.readyState === 1 && unansweredPing && now - unansweredPing > 10000) { lostWhy = 'no reply from the PC for 10 s'; connectionLost(); return; }
  if (!unansweredPing) unansweredPing = now;
  send(JSON.stringify({ t: 'ping', c: now }));
}, 1000);

function onText(m) {
  if (m.t === 'games' && !onText.told) { onText.told = true; report(navigator.userAgent.replace(/^Mozilla\/5\.0 /, '').slice(0, 150) + ' | capture ' + (stage.requestPointerLock ? 'yes' : 'no') + ', UDP ' + (udpBlocked ? 'off' : 'on') + (appleTouch ? ', Apple engine' : '') + (decodeCap ? ', at most ' + decodeCap + 'p' : '')); }
  if (m.t === 'taken') { takenElsewhere(); return; }
  if (m.t === 'games') {
    renderGames(m.list);
    if (rejoin && playing) {                    // reconnected mid-game: pick the stream back up
      rejoin = false;
      report(`reconnected after: ${lostWhy || 'the connection closed'}`); lostWhy = '';
      showToast(`Reconnecting to ${playing.name}…`);
      streamSettings().then(cfg => send(JSON.stringify({ t: 'play', id: playing.id, ...cfg })));
    }
  } else if (m.t === 'udp') {
    if (!udpBlocked) openUdp(m.token);
  } else if (m.t === 'state') {
    if (m.s === 'starting') showToast(`Starting ${m.name}…`);
    else if (m.s === 'playing') showToast(`Connecting to ${m.name}…`);
    else if (m.s === 'attention') { showToast(m.msg); attentionUntil = performance.now() + 12000; }
    else if (m.s === 'error') { leaveGame(); setStatus(m.msg, true); }
  } else if (m.t === 'ended') {
    const name = playing ? playing.name : 'The game';
    leaveGame();
    setStatus(`${name} was closed.`);
  } else if (m.t === 'cfg') {
    streamCfg = m;
    watchForPicture();
    configureDecoder();
  } else if (m.t === 'pong') {
    unansweredPing = 0;
    rtt = performance.now() - m.c;
    if (rtt <= bestRtt) { bestRtt = rtt; clockOffset = m.h - (m.c + rtt / 2); }
  } else if (m.t === 'stat') {
    st.host = m;
    $('netMark').style.display = m.slow && playing ? 'block' : 'none';   // shown only while the connection is the problem
    // Remember the bitrate this connection settled on, so the next game starts there instead of too high.
    if (gotPicture && m.target && ++statCount % 10 === 0) localStorage.setItem('pfoLastBitrate', String(m.target));
    checkStream(m);
  }
}

// Once a second the PC says how many frames it sent. If it is sending and nothing arrives here, or frames arrive
// and no picture comes out, the stream is frozen: fix it without waiting for the player to notice.
let rxVideo = 0, shownVideo = 0, silent = 0, blind = 0, statCount = 0;
function checkStream(m) {
  if (!playing || !streamCfg || !gotPicture || document.hidden) { rxVideo = 0; shownVideo = 0; silent = 0; blind = 0; return; }
  silent = m.fps >= 5 && rxVideo === 0 ? silent + 1 : 0;
  blind = m.fps >= 5 && rxVideo > 0 && shownVideo === 0 ? blind + 1 : 0;
  rxVideo = 0; shownVideo = 0;
  if (silent >= 3) {
    silent = 0;
    if (wt) {
      report('the PC is sending but nothing arrives over UDP: going back to the WebSocket');
      blockUdp();
      closeUdp();
      wakeStream();
    } else {
      report('the PC is sending but nothing arrives: reconnecting');
      lostWhy = 'no video arriving';
      connectionLost();
    }
  } else if (blind >= 3) {
    blind = 0;
    report('video arrives but no picture is shown: restarting the decoder');
    configureDecoder();
  }
}

// ------------------------------------------------------------------ video

async function configureDecoder() {
  const cfg = streamCfg;
  if (decoder && decoder.state !== 'closed') decoder.close();
  pending.clear();
  held.clear();
  waitingKey = true;
  lastSeq = -1;
  const d = new VideoDecoder({
    output: onFrame,
    error: e => {
      console.error('decoder error', e);
      report(`decoder error (${cfg.codec}): ${e && e.message}`);
      if (decoder === d && gotPicture && cfg.height > 1080 && !decodeCap && !settings.size) {
        // This device showed the picture until it grew: its decoder cannot take the larger size. Stay at 1080p.
        decodeCap = 1080;
        localStorage.setItem('pfoDecodeCap', '1080');
        report('the decoder fails above 1080p: keeping the picture at 1080p');
        streamSettings().then(c => send(JSON.stringify({ t: 'set', ...c })));
      }
      if (decoder === d && !gotPicture && ++decoderErrors >= 3 && !goodCodecs.has(cfg.codec)) { clearTimeout(pictureTimer); tryNextCodec(); return; }
      // Failing again and again: a new decoder alone does not help, so the whole stream is started again.
      const now = performance.now();
      errorTimes = errorTimes.filter(t => now - t < 10000);
      errorTimes.push(now);
      if (decoder === d && errorTimes.length >= 3 && restarts < 2) {
        errorTimes = []; restarts++;
        report('the decoder keeps failing: starting the stream again');
        restartStream();
        return;
      }
      if (decoder === d) setTimeout(() => { if (decoder === d) configureDecoder(); }, 200);
    },
  });
  decoder = d;
  const base = { codec: (cfg.hdr && CODECS_HDR[cfg.codec]) || CODECS[cfg.codec], optimizeForLatency: true };
  setHdrOutput(!!cfg.hdr);
  let conf = { ...base, hardwareAcceleration: 'prefer-hardware' };
  try { if (!(await VideoDecoder.isConfigSupported(conf)).supported) conf = base; } catch { conf = base; }
  if (decoder !== d) return;
  d.configure(conf);
  if (screenEl.width !== cfg.width || screenEl.height !== cfg.height) { screenEl.width = cfg.width; screenEl.height = cfg.height; }
  layout();
  send('{"t":"idr"}');
}

const ack = new DataView(new ArrayBuffer(5));
ack.setUint8(0, 5);

const held = new Map();                        // frames waiting for the full frame they build on
function hold(seq, buf) {
  held.set(seq, buf);
  if (held.size > 180) held.delete(held.keys().next().value);
}

function decodeFrame(dv, buf, key) {
  const cap = dv.getFloat64(8, true);
  const ts = Math.round(cap * 1000);
  pending.set(ts, { recv: performance.now(), cap, enc: dv.getUint16(2, true) / 10 });
  if (pending.size > 240) pending.delete(pending.keys().next().value);
  decoder.decode(new EncodedVideoChunk({ type: key ? 'key' : 'delta', timestamp: ts, data: new Uint8Array(buf, 16) }));
}

const SOUND_STEPS = [7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130, 143,
  157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878,
  2066, 2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493, 10442, 11487, 12635, 13899, 15289,
  16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767];
const SOUND_MOVES = [-1, -1, -1, -1, 2, 4, 6, 8];
const soundLast = [0, 0];                      // the last sample played per side, to smooth the join between blocks

// Turns a small-sound block back into ordinary 16-bit stereo at the full sample rate.
function unpackSound(dv, length) {
  const predicted = [dv.getInt16(8, true), dv.getInt16(12, true)], index = [dv.getUint8(10), dv.getUint8(14)];
  const n = length - 16, out = new Int16Array(n * 4);
  for (let i = 0; i < n; i++) {
    const byte = dv.getUint8(16 + i);
    for (let ch = 0; ch < 2; ch++) {
      const code = (byte >> (4 * ch)) & 15, step = SOUND_STEPS[Math.min(index[ch], 88)];
      let delta = step >> 3;
      if (code & 4) delta += step;
      if (code & 2) delta += step >> 1;
      if (code & 1) delta += step >> 2;
      predicted[ch] = Math.max(-32768, Math.min(32767, predicted[ch] + (code & 8 ? -delta : delta)));
      index[ch] = Math.max(0, Math.min(88, index[ch] + SOUND_MOVES[code & 7]));
      out[i * 4 + ch] = (soundLast[ch] + predicted[ch]) >> 1;   // back to the full rate: one sample in between
      out[i * 4 + 2 + ch] = predicted[ch];
      soundLast[ch] = predicted[ch];
    }
  }
  return out;
}

function onBinary(buf) {
  const dv = new DataView(buf);
  switch (dv.getUint8(0)) {
    case 1: {
      const seq = dv.getUint32(4, true);
      rxVideo++;
      ack.setUint32(1, seq, true);
      sendFast(ack.buffer);
      if (!decoder || decoder.state !== 'configured') return;
      const key = (dv.getUint8(1) & 1) !== 0;
      if (key) {
        // Full frames come over the reliable WebSocket; frames that follow them may have arrived first over UDP.
        if (lastSeq >= 0 && seq <= lastSeq) return;
        waitingKey = false;
        lastSeq = seq;
        decodeFrame(dv, buf, true);
        for (const k of [...held.keys()]) if (k <= seq) held.delete(k);
        while (held.has(lastSeq + 1)) {
          const next = held.get(lastSeq + 1);
          held.delete(lastSeq + 1);
          lastSeq++;
          decodeFrame(new DataView(next), next, false);
        }
        return;
      }
      if (waitingKey) { hold(seq, buf); return; }
      if (seq <= lastSeq) return;                                // a late copy of something already shown
      if (seq !== lastSeq + 1) {                                 // a frame was lost beyond repair: need a fresh full frame
        st.lost++;
        hold(seq, buf);
        askKeyframe();
        return;
      }
      if (decoder.decodeQueueSize > 4) {           // decoder cannot keep up: skip ahead to a fresh keyframe
        askKeyframe();
        return;
      }
      lastSeq = seq;
      decodeFrame(dv, buf, false);
      break;
    }
    case 2: {
      audioRate = dv.getUint32(4, true);
      if (audioNode && audioCtx.sampleRate === audioRate) {
        const pcm = new Int16Array(buf.slice(8));
        audioNode.port.postMessage(pcm, [pcm.buffer]);
      }
      break;
    }
    case 6: {                                  // small sound for a slow connection: half rate, 4 bits a sample
      audioRate = dv.getUint32(4, true);
      if (audioNode && audioCtx.sampleRate === audioRate) {
        const pcm = unpackSound(dv, buf.byteLength);
        audioNode.port.postMessage(pcm, [pcm.buffer]);
      }
      break;
    }
    case 3:
      cur.visible = dv.getUint8(1) !== 0;
      cur.x = dv.getInt16(2, true);
      cur.y = dv.getInt16(4, true);
      placeCursor();
      break;
    case 4: {
      const w = dv.getUint16(2, true), h = dv.getUint16(4, true);
      cur.hx = dv.getUint16(6, true);
      cur.hy = dv.getUint16(8, true);
      cursorEl.width = w;
      cursorEl.height = h;
      cursorCtx.putImageData(new ImageData(new Uint8ClampedArray(buf.slice(12)), w, h), 0, 0);
      cur.has = true;
      placeCursor();
      break;
    }
  }
}

// HDR frames cannot be drawn on a normal canvas without losing their range, so they go to a <video> element instead.
function setHdrOutput(on) {
  if (on === !!hdrWriter) return;
  if (hdrWriter) { hdrWriter.close().catch(() => {}); hdrWriter = null; hdrScreen.srcObject = null; }
  if (on) {
    const track = new MediaStreamTrackGenerator({ kind: 'video' });
    hdrWriter = track.writable.getWriter();
    hdrScreen.srcObject = new MediaStream([track]);
    hdrScreen.play().catch(() => {});
  }
  hdrScreen.style.display = on ? 'block' : 'none';
  screenEl.style.display = on ? 'none' : 'block';
}

function onFrame(frame) {
  const now = performance.now();
  if (screenEl.width !== frame.displayWidth || screenEl.height !== frame.displayHeight) {
    screenEl.width = frame.displayWidth;
    screenEl.height = frame.displayHeight;
    layout();
  }
  const ts = frame.timestamp;
  if (hdrWriter) hdrWriter.write(frame).catch(() => frame.close());   // the video element takes the frame over
  else ctx2d.drawImage(frame, 0, 0);
  if (toast.style.display !== 'none' && performance.now() > attentionUntil) showToast('');
  if (!gotPicture) { if (streamCfg) goodCodecs.add(streamCfg.codec); setTimeout(() => { if (gotPicture) restarts = 0; }, 15000); }
  gotPicture = true; decoderErrors = 0; shownVideo++;
  const m = pending.get(ts);
  if (!hdrWriter) frame.close();
  if (m) {
    pending.delete(ts);
    st.frames++;
    st.decodeSum += now - m.recv;
    st.totalSum += now + clockOffset - m.cap;
    st.encSum += m.enc;
  }
}

// Fit the picture into the window, keeping its shape.
function layout() {
  // Everything is laid out in the game window's own size, also when the picture is sent smaller and stretched back.
  const W = stage.clientWidth, H = stage.clientHeight;
  const w = (streamCfg && streamCfg.srcWidth) || screenEl.width, h = (streamCfg && streamCfg.srcHeight) || screenEl.height;
  screenEl.style.width = w + 'px';
  screenEl.style.height = h + 'px';
  view.scale = Math.min(W / w, H / h);
  view.left = (W - w * view.scale) / 2;
  view.top = (H - h * view.scale) / 2;
  screenEl.style.transform = `translate(${view.left}px,${view.top}px) scale(${view.scale})`;
  hdrScreen.style.width = w + 'px';
  hdrScreen.style.height = h + 'px';
  hdrScreen.style.transform = screenEl.style.transform;
  placeCursor();
}
addEventListener('resize', layout);

// The host mouse pointer is drawn here in the browser instead of inside the video, so it never waits for a video frame.
function placeCursor() {
  if (!cur.visible || !cur.has) { cursorEl.style.display = 'none'; return; }
  cursorEl.style.display = 'block';
  cursorEl.style.transform =
    `translate(${view.left + (cur.x - cur.hx) * view.scale}px,${view.top + (cur.y - cur.hy) * view.scale}px) scale(${view.scale})`;
}

// ------------------------------------------------------------------ audio

let audioGain = null;
function applyVolume() {
  $('volumeText').textContent = settings.volume + '%';
  if (audioGain) audioGain.gain.value = settings.volume / 100;
}

async function startAudio() {
  if (audioCtx && audioCtx.sampleRate === audioRate) { await audioCtx.resume(); return; }
  if (audioCtx) audioCtx.close();
  audioNode = null;
  audioCtx = new AudioContext({ sampleRate: audioRate, latencyHint: 'interactive' });
  await audioCtx.audioWorklet.addModule('/pcm-worklet.js');
  audioNode = new AudioWorkletNode(audioCtx, 'pcm-player', { numberOfInputs: 0, outputChannelCount: [2] });
  audioGain = audioCtx.createGain();
  audioGain.gain.value = settings.volume / 100;
  audioNode.connect(audioGain).connect(audioCtx.destination);
}

// ------------------------------------------------------------------ input

// KeyboardEvent.code -> PC scancode (0xE0xx = extended key). Physical keys, so the PC's own keyboard layout applies.
const SC = {
  Escape: 0x01, Digit1: 0x02, Digit2: 0x03, Digit3: 0x04, Digit4: 0x05, Digit5: 0x06, Digit6: 0x07, Digit7: 0x08, Digit8: 0x09,
  Digit9: 0x0A, Digit0: 0x0B, Minus: 0x0C, Equal: 0x0D, Backspace: 0x0E, Tab: 0x0F, KeyQ: 0x10, KeyW: 0x11, KeyE: 0x12, KeyR: 0x13,
  KeyT: 0x14, KeyY: 0x15, KeyU: 0x16, KeyI: 0x17, KeyO: 0x18, KeyP: 0x19, BracketLeft: 0x1A, BracketRight: 0x1B, Enter: 0x1C,
  ControlLeft: 0x1D, KeyA: 0x1E, KeyS: 0x1F, KeyD: 0x20, KeyF: 0x21, KeyG: 0x22, KeyH: 0x23, KeyJ: 0x24, KeyK: 0x25, KeyL: 0x26,
  Semicolon: 0x27, Quote: 0x28, Backquote: 0x29, ShiftLeft: 0x2A, Backslash: 0x2B, KeyZ: 0x2C, KeyX: 0x2D, KeyC: 0x2E, KeyV: 0x2F,
  KeyB: 0x30, KeyN: 0x31, KeyM: 0x32, Comma: 0x33, Period: 0x34, Slash: 0x35, ShiftRight: 0x36, NumpadMultiply: 0x37, AltLeft: 0x38,
  Space: 0x39, CapsLock: 0x3A, F1: 0x3B, F2: 0x3C, F3: 0x3D, F4: 0x3E, F5: 0x3F, F6: 0x40, F7: 0x41, F8: 0x42, F9: 0x43, F10: 0x44,
  Pause: 0x45, ScrollLock: 0x46, Numpad7: 0x47, Numpad8: 0x48, Numpad9: 0x49, NumpadSubtract: 0x4A, Numpad4: 0x4B, Numpad5: 0x4C,
  Numpad6: 0x4D, NumpadAdd: 0x4E, Numpad1: 0x4F, Numpad2: 0x50, Numpad3: 0x51, Numpad0: 0x52, NumpadDecimal: 0x53,
  IntlBackslash: 0x56, F11: 0x57, F12: 0x58,
  NumpadEnter: 0xE01C, ControlRight: 0xE01D, NumpadDivide: 0xE035, PrintScreen: 0xE037, AltRight: 0xE038, NumLock: 0xE045,
  Home: 0xE047, ArrowUp: 0xE048, PageUp: 0xE049, ArrowLeft: 0xE04B, ArrowRight: 0xE04D, End: 0xE04F, ArrowDown: 0xE050,
  PageDown: 0xE051, Insert: 0xE052, Delete: 0xE053, MetaLeft: 0xE05B, MetaRight: 0xE05C, ContextMenu: 0xE05D,
};

const keyMsg = new DataView(new ArrayBuffer(4));
keyMsg.setUint8(0, 4);
function sendKey(code, down) {
  const sc = SC[code];
  if (!sc) return;
  keyMsg.setUint16(1, sc, true);
  keyMsg.setUint8(3, down ? 1 : 0);
  send(keyMsg.buffer);
}

addEventListener('keydown', e => {
  if (!captured) return;
  e.preventDefault();
  if (e.code === 'KeyQ' && e.ctrlKey && e.altKey && e.shiftKey) { release(); return; }
  sendKey(e.code, true);
}, true);
addEventListener('keyup', e => {
  if (!captured) return;
  e.preventDefault();
  sendKey(e.code, false);
}, true);

const moveMsg = new DataView(new ArrayBuffer(5));
moveMsg.setUint8(0, 1);
const clamp16 = v => Math.max(-32768, Math.min(32767, v));
function onMove(e) {
  if (!captured || e.pointerType === 'touch') return;
  if (touchMode) return;                       // handled as pointer events below
  const dx = Math.round(e.movementX), dy = Math.round(e.movementY);
  if (dx === 0 && dy === 0) return;
  moveMsg.setInt16(1, clamp16(dx), true);
  moveMsg.setInt16(3, clamp16(dy), true);
  sendFast(moveMsg.buffer);
}
// 'pointerrawupdate' delivers every mouse sample immediately; plain 'mousemove' is held back to the screen refresh.
stage.addEventListener('onpointerrawupdate' in stage ? 'pointerrawupdate' : 'mousemove', onMove);

// A mouse on a device that cannot capture it (iPad): the pointer follows the mouse's place on the picture, and while
// a button is held its movement is sent as movement, which is what a game reads to turn the camera.
const loose = { x: 0, y: 0, fx: 0, fy: 0, buttons: 0 };
const seen = {};                               // which input events arrive here, told to the PC log once
for (const type of ['pointermove', 'pointerdown', 'pointerup', 'pointercancel']) stage.addEventListener(type, e => mouseWithoutCapture(e));
function mouseWithoutCapture(e) {
  if (!touchMode || e.pointerType !== 'mouse') return;
  e.preventDefault();
  seen[e.type] = (seen[e.type] || 0) + 1;
  // Buttons are read from every event, so a press is never missed whichever event the browser reports it in.
  for (const [bit, b] of [[1, 0], [2, 2], [4, 1]]) {
    if ((e.buttons & bit) !== (loose.buttons & bit)) touchButton(b, !!(e.buttons & bit));
  }
  loose.buttons = e.buttons;
  if (e.type === 'pointerdown') { try { stage.setPointerCapture(e.pointerId); } catch { /* optional */ } loose.x = e.clientX; loose.y = e.clientY; pointAt(e); return; }
  const dx = e.clientX - loose.x, dy = e.clientY - loose.y;
  loose.x = e.clientX; loose.y = e.clientY;
  if (!e.buttons) { loose.fx = loose.fy = 0; pointAt(e); return; }
  loose.fx += dx / view.scale; loose.fy += dy / view.scale;
  const mx = Math.trunc(loose.fx), my = Math.trunc(loose.fy);
  if (!mx && !my) return;
  loose.fx -= mx; loose.fy -= my;
  moveMsg.setInt16(1, clamp16(mx), true);
  moveMsg.setInt16(3, clamp16(my), true);
  sendFast(moveMsg.buffer.slice(0));
}

const btnMsg = new Uint8Array(3);
btnMsg[0] = 2;
function onButton(e, down) {
  if (!captured || touchMode) return;
  e.preventDefault();
  if (e.button > 4) return;
  btnMsg[1] = e.button === 1 ? 1 : e.button === 2 ? 2 : e.button;   // 0 left, 1 middle, 2 right, 3 back, 4 forward
  btnMsg[2] = down ? 1 : 0;
  send(btnMsg.slice().buffer);
}
stage.addEventListener('mousedown', e => onButton(e, true));
stage.addEventListener('mouseup', e => onButton(e, false));
// The right button belongs to the game: no browser menu, on any element and before anything else sees it.
for (const type of ['contextmenu', 'auxclick']) document.addEventListener(type, e => { if (playing || (e.target.closest && e.target.closest('#stage'))) e.preventDefault(); }, { capture: true });
stage.addEventListener('pointerdown', e => { if (captured && e.button === 2) e.preventDefault(); });
document.addEventListener('selectionchange', () => {   // and should something get selected anyway, drop it at once
  const sel = getSelection();
  if (playing && captured && sel && !sel.isCollapsed) sel.removeAllRanges();
});
document.addEventListener('selectstart', e => { if (playing && captured) e.preventDefault(); });

const wheelMsg = new DataView(new ArrayBuffer(5));
wheelMsg.setUint8(0, 3);
stage.addEventListener('wheel', e => {
  e.preventDefault();
  if (!captured) return;
  const unit = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 800 : 1;   // lines / pages -> pixels
  wheelMsg.setInt16(1, clamp16(Math.round(-e.deltaY * unit * 1.2)), true);
  wheelMsg.setInt16(3, clamp16(Math.round(e.deltaX * unit * 1.2)), true);
  send(wheelMsg.buffer);
}, { passive: false });

// ------------------------------------------------------------------ library, play, pause

const TILE_COLOURS = [['#3b4cca', '#7b2ff7'], ['#0f766e', '#22c55e'], ['#b45309', '#f59e0b'], ['#9f1239', '#f43f5e'], ['#1e3a8a', '#06b6d4'], ['#581c87', '#db2777']];

function renderGames(list) {
  gamesEl.replaceChildren();
  if (!playing) setStatus(list.length ? 'Pick a game to play.' : 'No games were found on the PC.', !list.length);
  for (const g of list) {
    let h = 0;
    for (const ch of g.name) h = (h * 31 + ch.codePointAt(0)) >>> 0;
    const [c1, c2] = TILE_COLOURS[h % TILE_COLOURS.length];
    const tile = document.createElement('button');
    tile.className = 'game';
    tile.style.background = `linear-gradient(135deg, ${c1}, ${c2})`;
    const add = (cls, text) => { const el = document.createElement('span'); el.className = cls; el.textContent = text; tile.append(el); };
    add('letter', g.name.trim().charAt(0).toUpperCase());
    if (g.art) {
      // Pictures come from the PC itself (Steam's artwork cache or the game's own icon).
      const img = document.createElement('img');
      img.className = g.art;
      img.alt = '';
      img.loading = 'lazy';
      img.addEventListener('load', () => tile.classList.add('has-' + g.art));
      img.addEventListener('error', () => img.remove());
      img.src = '/art/' + encodeURIComponent(g.id);
      tile.append(img);
      if (g.art === 'cover') add('shade', '');
    }
    if (g.running) add('badge', 'Running');
    add('name', g.name);
    add('source', g.source);
    tile.addEventListener('click', () => startGame(g));
    gamesEl.append(tile);
  }
}

// Fullscreen, keyboard and mouse capture all need a click, so they happen right in the tile / Resume click.
async function capture() {
  try { await startAudio(); } catch (e) { console.warn('audio unavailable', e); }
  try { if (!document.fullscreenElement) await document.documentElement.requestFullscreen(); } catch { /* still playable windowed */ }
  try { if (navigator.keyboard && navigator.keyboard.lock) await navigator.keyboard.lock(); } catch { /* Esc will exit instead */ }
  if (touchOnly) { setTouchMode(true); }
  else {
    await lockPointer();
    if (document.pointerLockElement !== stage && !navigator.maxTouchPoints) {
      // Browsers refuse a new mouse capture for about a second after Esc released it. Try once more.
      await new Promise(r => setTimeout(r, 1300));
      await lockPointer();
    }
    if (document.pointerLockElement !== stage && navigator.maxTouchPoints) setTouchMode(true);   // no mouse capture here: play by touch
  }
  wakeStream();
  try { if (navigator.wakeLock) await navigator.wakeLock.request('screen'); } catch { /* optional */ }
}

async function lockPointer() {
  if (document.pointerLockElement === stage) return;
  try { await stage.requestPointerLock({ unadjustedMovement: true }); }
  catch { try { await stage.requestPointerLock(); } catch { /* the pause menu stays up; Resume tries again */ } }
}

// Make sure a live picture is showing: rebuild the decoder if the browser shut it down, and ask for a fresh full frame.
function wakeStream() {
  if (!playing || !streamCfg) return;
  if (!decoder || decoder.state !== 'configured') configureDecoder();
  else { waitingKey = true; send('{"t":"idr"}'); }
}
document.addEventListener('visibilitychange', () => { if (!document.hidden) wakeStream(); });

async function startGame(g) {
  playing = { id: g.id, name: g.name };
  streamCfg = null;
  ctx2d.fillRect(0, 0, screenEl.width, screenEl.height);
  library.classList.add('hidden');
  $('pauseTitle').textContent = g.name;
  showToast(g.running ? `Connecting to ${g.name}…` : `Starting ${g.name}…`);
  send(JSON.stringify({ t: 'play', id: g.id, ...(await streamSettings()) }));
  await capture();
  updateOverlays();
}

function showLibrary() {
  clearTimeout(pictureTimer);
  playing = null;
  streamCfg = null;
  showToast('');
  library.classList.remove('hidden');
  updateOverlays();
}

function leaveGame() {
  $('netMark').style.display = 'none';
  if (touchMode) setTouchMode(false);
  if (document.pointerLockElement) document.exitPointerLock();
  if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
  if (decoder && decoder.state !== 'closed') decoder.close();
  setHdrOutput(false);
  showLibrary();
  send('{"t":"games"}');
}

function updateOverlays() {
  pause.classList.toggle('hidden', !playing || captured);
  stage.classList.toggle('captured', captured);
}

function release() {
  if (touchMode) setTouchMode(false);
  if (document.pointerLockElement) document.exitPointerLock();
}

document.addEventListener('pointerlockchange', () => {
  captured = document.pointerLockElement === stage;
  if (!captured) {
    send('{"t":"release"}');                    // never leave a key held down on the PC
    if (navigator.keyboard && navigator.keyboard.unlock) navigator.keyboard.unlock();
  }
  updateOverlays();
});
addEventListener('blur', () => send('{"t":"release"}'));

// ------------------------------------------------------------------ playing by touch (tablet, phone)
// Safari on iPad and iPhone cannot capture the mouse at all, and a finger is not a mouse anyway. So:
//   tap = click where you touch,  drag = drag with the left button,  hold then drag = right button,
//   two-finger tap = right click,  two fingers up/down or pinch = mouse wheel.
const touchOnly = navigator.maxTouchPoints > 0 && (!stage.requestPointerLock || !matchMedia('(any-pointer: fine)').matches);
let touchMode = false, gesture = null;
const touchBar = $('touchBar'), touchKeys = $('touchKeys');
if (navigator.maxTouchPoints > 0) $('pauseHint').textContent = 'By touch: tap to click, drag to drag with the left button, hold then drag for the right button, tap with two fingers for a right click, move two fingers or pinch for the mouse wheel. The game keeps running on your PC.';

function setTouchMode(on) {
  if (on && !touchMode) {
    report('browser: ' + navigator.userAgent.replace(/^Mozilla\/5\.0 /, '').slice(0, 150));
    report(`playing without mouse capture: capture ${stage.requestPointerLock ? 'refused' : 'does not exist in this browser'}, touch points ${navigator.maxTouchPoints}, mouse present ${matchMedia('(any-pointer: fine)').matches}`);
    setTimeout(() => report('input seen: ' + (Object.entries(seen).map(([k, v]) => k + ' ' + v).join(', ') || 'none')), 15000);
  }
  touchMode = on;
  captured = on;
  touchBar.classList.toggle('hidden', !on);
  if (!on) { endGesture(); touchKeys.blur(); send('{"t":"release"}'); }
  updateOverlays();
}

const absMsg = new DataView(new ArrayBuffer(5));
absMsg.setUint8(0, 7);
function pointAt(t) {
  const w = (streamCfg && streamCfg.srcWidth) || screenEl.width, h = (streamCfg && streamCfg.srcHeight) || screenEl.height;
  absMsg.setUint16(1, Math.max(0, Math.min(w - 1, Math.round((t.clientX - view.left) / view.scale))), true);
  absMsg.setUint16(3, Math.max(0, Math.min(h - 1, Math.round((t.clientY - view.top) / view.scale))), true);
  send(absMsg.buffer.slice(0));
}
function touchButton(b, down) { send(new Uint8Array([2, b, down ? 1 : 0]).buffer); }
function endGesture() {
  if (!gesture) return;
  clearTimeout(gesture.timer);
  if (gesture.button >= 0) touchButton(gesture.button, false);
  gesture = null;
}
const middle = ts => ({ x: (ts[0].clientX + ts[1].clientX) / 2, y: (ts[0].clientY + ts[1].clientY) / 2, d: Math.hypot(ts[0].clientX - ts[1].clientX, ts[0].clientY - ts[1].clientY) });

stage.addEventListener('touchstart', e => {
  if (!touchMode) return;
  seen.touchstart = (seen.touchstart || 0) + 1;
  e.preventDefault();
  if (document.activeElement === touchKeys && e.touches.length === 1) { /* keep typing: the keyboard stays up */ }
  if (e.touches.length === 1) {
    endGesture();
    const t = e.touches[0];
    const g = gesture = { x: t.clientX, y: t.clientY, fx: 0, fy: 0, far: 0, button: -1, t0: performance.now(), timer: 0 };
    pointAt(t);
    g.timer = setTimeout(() => {              // held still: the right button goes down until the finger lifts
      if (gesture === g && g.button < 0) { g.button = 2; touchButton(2, true); if (navigator.vibrate) navigator.vibrate(15); }
    }, 450);
  } else if (e.touches.length === 2) {
    const t0 = gesture ? gesture.t0 : performance.now();
    endGesture();
    gesture = { two: true, ...middle(e.touches), far: 0, wheel: 0, button: -1, t0, timer: 0 };
  }
}, { passive: false });

stage.addEventListener('touchmove', e => {
  if (!touchMode || !gesture) return;
  e.preventDefault();
  const g = gesture;
  if (g.two) {
    if (e.touches.length < 2) return;
    const m = middle(e.touches);
    const pinch = m.d - g.d, slide = g.y - m.y;
    const amount = Math.abs(pinch) > Math.abs(slide) ? pinch : -slide;
    g.far += Math.abs(m.x - g.x) + Math.abs(m.y - g.y) + Math.abs(pinch);
    g.wheel += amount * 4.8;
    Object.assign(g, m);
    const whole = Math.trunc(g.wheel / 120) * 120;   // in steps, like a wheel
    if (whole) { g.wheel -= whole; wheelMsg.setInt16(1, clamp16(whole), true); wheelMsg.setInt16(3, 0, true); send(wheelMsg.buffer.slice(0)); }
    return;
  }
  const t = e.touches[0];
  const dx = t.clientX - g.x, dy = t.clientY - g.y;
  g.x = t.clientX; g.y = t.clientY;
  g.far += Math.abs(dx) + Math.abs(dy);
  if (g.button < 0) {
    if (g.far < 10) return;
    clearTimeout(g.timer);
    g.button = 0; touchButton(0, true);
  }
  g.fx += dx / view.scale; g.fy += dy / view.scale;
  const mx = Math.trunc(g.fx), my = Math.trunc(g.fy);
  if (!mx && !my) return;
  g.fx -= mx; g.fy -= my;
  moveMsg.setInt16(1, clamp16(mx), true);
  moveMsg.setInt16(3, clamp16(my), true);
  sendFast(moveMsg.buffer.slice(0));
}, { passive: false });

function touchDone(e) {
  if (!touchMode || !gesture) return;
  e.preventDefault();
  if (e.touches.length) return;                // wait for the last finger
  const g = gesture, quick = performance.now() - g.t0 < 400;
  clearTimeout(g.timer);
  gesture = null;
  if (g.two) { if (g.far < 16 && quick) { touchButton(2, true); setTimeout(() => touchButton(2, false), 50); } return; }
  if (g.button >= 0) { touchButton(g.button, false); return; }
  touchButton(0, true); setTimeout(() => touchButton(0, false), 50);   // a tap
}
stage.addEventListener('touchend', touchDone, { passive: false });
stage.addEventListener('touchcancel', e => { if (touchMode) { e.preventDefault(); endGesture(); } }, { passive: false });

// The tablet's own on-screen keyboard types into a hidden field; what changes there is replayed as key presses.
const CHAR_KEYS = { ' ': 'Space', '\n': 'Enter', '-': 'Minus', '=': 'Equal', '[': 'BracketLeft', ']': 'BracketRight', '\\': 'Backslash', ';': 'Semicolon', "'": 'Quote', '`': 'Backquote', ',': 'Comma', '.': 'Period', '/': 'Slash' };
const SHIFTED = { '!': 'Digit1', '@': 'Digit2', '#': 'Digit3', '$': 'Digit4', '%': 'Digit5', '^': 'Digit6', '&': 'Digit7', '*': 'Digit8', '(': 'Digit9', ')': 'Digit0', '_': 'Minus', '+': 'Equal', '{': 'BracketLeft', '}': 'BracketRight', '|': 'Backslash', ':': 'Semicolon', '"': 'Quote', '~': 'Backquote', '<': 'Comma', '>': 'Period', '?': 'Slash' };
function tapKey(code, shift) {
  if (!SC[code]) return;
  if (shift) sendKey('ShiftLeft', true);
  sendKey(code, true); sendKey(code, false);
  if (shift) sendKey('ShiftLeft', false);
}
function typeChar(ch) {
  if (/[a-z]/.test(ch)) tapKey('Key' + ch.toUpperCase(), false);
  else if (/[A-Z]/.test(ch)) tapKey('Key' + ch, true);
  else if (/[0-9]/.test(ch)) tapKey('Digit' + ch, false);
  else if (CHAR_KEYS[ch]) tapKey(CHAR_KEYS[ch], false);
  else if (SHIFTED[ch]) tapKey(SHIFTED[ch], true);
}
const KEEP = '\u200b';                          // one invisible character stays in the field, so Backspace always has something to delete
let typed = KEEP;
touchKeys.value = KEEP;
touchKeys.addEventListener('input', () => {
  const now = touchKeys.value;
  let same = 0;
  while (same < typed.length && same < now.length && typed[same] === now[same]) same++;
  for (let i = typed.length; i > same; i--) tapKey('Backspace', false);
  for (const ch of now.slice(same)) typeChar(ch);
  typed = now;
  if (!now.startsWith(KEEP) || now.length > 60) { typed = touchKeys.value = KEEP; }
});
touchKeys.addEventListener('keydown', e => {
  if (!SC[e.code] && e.key === 'Enter') { e.preventDefault(); tapKey('Enter', false); }
});
$('touchKb').addEventListener('click', () => { if (document.activeElement === touchKeys) touchKeys.blur(); else { touchKeys.focus(); touchKeys.setSelectionRange(typed.length, typed.length); } });
$('touchEsc').addEventListener('click', () => tapKey('Escape', false));
$('touchMenu').addEventListener('click', () => setTouchMode(false));

$('resume').addEventListener('click', capture);
$('back').addEventListener('click', () => { send('{"t":"stop"}'); leaveGame(); });

// ------------------------------------------------------------------ settings + stats

function saveSettings() { localStorage.setItem('pfo', JSON.stringify(settings)); }
async function applySettings() {
  saveSettings();
  if (playing) send(JSON.stringify({ t: 'set', ...(await streamSettings()) }));
}
for (const id of ['codec', 'fps', 'bitrate', 'size']) {
  $(id).value = String(settings[id]);
  $(id).addEventListener('change', e => { settings[id] = id === 'codec' ? e.target.value : +e.target.value; applySettings(); });
}
$('volume').value = String(settings.volume);
$('volume').addEventListener('input', e => { settings.volume = +e.target.value; applyVolume(); saveSettings(); });
applyVolume();
for (const id of ['hdr', 'screensOff']) {
  $(id).checked = settings[id];
  $(id).addEventListener('change', e => { settings[id] = e.target.checked; applySettings(); });
}
$('adaptive').checked = settings.adaptive;
$('adaptive').addEventListener('change', e => { settings.adaptive = e.target.checked; applySettings(); });
$('stats').checked = settings.stats;
$('stats').addEventListener('change', e => { settings.stats = e.target.checked; saveSettings(); });
for (const id of ['openSettings', 'pauseSettings']) $(id).addEventListener('click', () => settingsPanel.classList.remove('hidden'));
$('closeSettings').addEventListener('click', () => settingsPanel.classList.add('hidden'));
$('logout').addEventListener('click', async () => {
  await fetch('/api/logout', { method: 'POST' });
  location.reload();
});

setInterval(() => {
  const show = settings.stats && playing && streamCfg;
  hud.style.display = show ? 'block' : 'none';
  if (show) {
    const n = st.frames || 1, h = st.host || {};
    const lines = [
      `${streamCfg.codec.toUpperCase()}${streamCfg.hdr ? ' HDR' : ''} ${streamCfg.width}x${streamCfg.height}${streamCfg.srcHeight > streamCfg.height ? ' (of ' + streamCfg.srcHeight + 'p)' : ''}  ${st.frames} fps  ${wt ? 'UDP' : 'TCP'}`,
      `bitrate  ${((h.kbps || 0) / 1000).toFixed(1)} / ${((h.target || 0) / 1000).toFixed(1)} Mbps   lost on the way ${h.loss || 0}%`,
      `network  ${rtt.toFixed(0)} ms round trip` + (h.queueMs > 15 ? `  (+${h.queueMs.toFixed(0)} ms queued)` : ''),
      `encode   ${(st.encSum / n).toFixed(1)} ms   decode ${(st.decodeSum / n).toFixed(1)} ms`,
      `capture to screen  ${st.frames ? (st.totalSum / n).toFixed(0) : '-'} ms`,
    ];
    if (h.dropped) lines.push(`dropped  ${h.dropped} frames`);
    if (st.repaired || st.lost) lines.push(`packets  ${st.repaired} repaired, ${st.lost} frames lost`);
    hud.textContent = lines.join('\n');
  }
  st.frames = 0; st.decodeSum = 0; st.totalSum = 0; st.encSum = 0; st.repaired = 0; st.lost = 0;
}, 1000);

connect();
