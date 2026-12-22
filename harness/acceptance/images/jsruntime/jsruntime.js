'use strict';
<<<<<<< HEAD
// V8 probes for the PV translator: WebAssembly out-of-bounds traps (the
// trap handler turns a guard-region SIGSEGV into a RuntimeError) from
// Liftoff and TurboFan code, a JIT-heavy JavaScript workload (inline
// caches, deoptimization, on-stack replacement, regexp tier-up, code churn)
// and worker threads passing a token through shared memory, two of which
// are terminated while spinning in Wasm and while blocked in Atomics.wait.
||||||| 5b21c59f6
// V8 probes for the PV translator, ported from the retired DynamoRIO language
// corpus: WebAssembly out-of-bounds traps (the trap handler turns a
// guard-region SIGSEGV into a RuntimeError) from Liftoff and TurboFan code, a
// JIT-heavy JavaScript workload (inline caches, deoptimization, on-stack
// replacement, regexp tier-up, code churn) and worker threads passing a token
// through shared memory, two of which are terminated while spinning in Wasm and
// while blocked in Atomics.wait.
=======
// V8 probes for the PV translator: WebAssembly out-of-bounds traps (the trap handler turns a
// guard-region SIGSEGV into a RuntimeError) from Liftoff and TurboFan code, a
// JIT-heavy JavaScript workload (inline caches, deoptimization, on-stack
// replacement, regexp tier-up, code churn) and worker threads passing a token
// through shared memory, two of which are terminated while spinning in Wasm and
// while blocked in Atomics.wait.
>>>>>>> origin/fix/drop-test-headers
//
// There is no untranslated control run on the application path, so the image
// judges itself. The driver (no arguments) runs every scenario in its own child
// process, with the V8 flags that scenario needs, and compares each emitted
// value with the expected value in SCENARIOS. The tier checks
// use --allow-natives-syntax, so a run whose optimizing compiler never fired
// fails instead of passing quietly.
//
// Usage: jsruntime.js | jsruntime.js scenario NAME

const { Worker, isMainThread, workerData, parentPort } = require('worker_threads');

// One fixed seed keeps every expected value a property of this source.
const SEED = 0x5eedb0a5;

function emit(key, value) {
  console.log(`${key} ${value}`);
}
function fail(msg) {
  console.log(`FAIL ${msg}`);
  process.exit(1);
}
const mix = (h, x) => Math.imul(h ^ (x | 0), 16777619) ^ (h >>> 13);
const hex = (h) => (h >>> 0).toString(16).padStart(8, '0');

// Results that exist only to keep warm-up and tier-probe calls from being
// dead code.
let sink = 0;

let rs = 1;
function rnd() { // xorshift32
  rs ^= rs << 13; rs >>>= 0;
  rs ^= rs >>> 17;
  rs ^= rs << 5; rs >>>= 0;
  return rs;
}

// %GetOptimizationStatus bit 4 (kOptimized) is set once the function runs
// optimized code, whichever tier produced it.
const V8_OPTIMIZED = 1 << 4;

// tierUp calls `more` until V8 has installed optimized code for `fn`, or until
// `budget` batches run out, which is a failure. Optimizing compilation runs on
// a background thread, so the number of batches is a scheduling detail and
// never reaches an expected value.
function tierUp(fn, budget, more) {
  for (let n = 0; n < budget; n++) {
    if (%GetOptimizationStatus(fn) & V8_OPTIMIZED) return true;
    more();
  }
  return false;
}

// ---------------------------------------------------------------------------
// wasm: a hand-assembled module.

function leb(n) {
  const b = [];
  do {
    let byte = n & 0x7f;
    n = Math.floor(n / 128);
    if (n) byte |= 0x80;
    b.push(byte);
  } while (n);
  return b;
}
const vec = (items) => [...leb(items.length), ...items.flat()];
const name = (s) => [...leb(s.length), ...Buffer.from(s)];
const section = (id, bytes) => [id, ...leb(bytes.length), ...bytes];
const I32 = 0x7f, I64 = 0x7e, V128 = 0x7b;
const get = (i) => [0x20, i], set = (i) => [0x21, i], i32c = (v) => [0x41, ...sleb(v)];
function sleb(n) {
  const b = [];
  for (;;) {
    const byte = n & 0x7f;
    n >>= 7;
    if ((n === 0 && !(byte & 0x40)) || (n === -1 && (byte & 0x40))) { b.push(byte); return b; }
    b.push(byte | 0x80);
  }
}

// [export name, params, results, locals, body]
const FUNCS = [
  ['load', [I32], [I32], [], [...get(0), 0x28, 2, 0]],
  ['store', [I32, I32], [], [], [...get(0), ...get(1), 0x36, 2, 0]],
  ['load64', [I32], [I64], [], [...get(0), 0x29, 3, 0]],
  ['load8far', [I32], [I32], [], [...get(0), 0x2d, 0, ...leb(1000)]],
  // sum(a, n): n consecutive i32 loads from a, so a range crossing the end
  // traps mid-loop.
  ['sum', [I32, I32], [I32], [[2, I32]], [
    0x02, 0x40, 0x03, 0x40,
    ...get(2), ...get(1), 0x4f, 0x0d, 1,
    ...get(3), ...get(0), ...get(2), ...i32c(2), 0x74, 0x6a, 0x28, 2, 0, 0x6a, ...set(3),
    ...get(2), ...i32c(1), 0x6a, ...set(2),
    0x0c, 0, 0x0b, 0x0b, ...get(3)]],
  ['div', [I32, I32], [I32], [], [...get(0), ...get(1), 0x6d]],
  ['trap', [], [], [], [0x00]],
  ['grow', [I32], [I32], [], [...get(0), 0x40, 0]],
  ['size', [], [I32], [], [0x3f, 0]],
  ['callind', [I32, I32], [I32], [], [...get(1), ...get(0), 0x11, 10, 0]],
  ['inc', [I32], [I32], [], [...get(0), ...i32c(1), 0x6a]],
  ['dbl', [I32], [I32], [], [...get(0), ...i32c(2), 0x6c]],
  ['rec', [I32], [I32], [], [...get(0), ...i32c(1), 0x6a, 0x10, 12]],
  ['simd', [I32], [I32], [[1, V128]], [
    ...get(0), 0xfd, 0x00, 4, 0, ...set(1),
    ...get(1), ...get(1), 0xfd, 0xae, 0x01, ...set(1),
    ...get(1), 0xfd, 0x1b, 0, ...get(1), 0xfd, 0x1b, 3, 0x73]],
  ['fill', [I32, I32, I32], [], [], [...get(0), ...get(1), ...get(2), 0xfc, 0x0b, 0]],
  ['store8huge', [I32, I32], [], [], [...get(0), ...get(1), 0x3a, 0, ...leb(0xfffffff0)]],
];

function moduleBytes() {
  const types = FUNCS.map(([, p, r]) => [0x60, ...vec(p), ...vec(r)]);
  const bodies = FUNCS.map(([, , , locals, code]) => {
    const body = [...vec(locals.map(([n, t]) => [n, t])), ...code, 0x0b];
    return [...leb(body.length), ...body];
  });
  const exports = FUNCS.map(([n], i) => [...name(n), 0x00, i]);
  exports.push([...name('mem'), 0x02, 0]);
  const idx = (n) => FUNCS.findIndex((f) => f[0] === n);
  return Uint8Array.from([
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
    ...section(1, vec(types)),
    ...section(3, vec(FUNCS.map((_, i) => leb(i)))),
    ...section(4, vec([[0x70, 0x00, 8]])),
    ...section(5, vec([[0x01, 1, 16]])),
    ...section(7, vec(exports)),
    // Table entries 0-3: inc, dbl, load and a function of the wrong type;
    // 4-7 are null.
    ...section(9, vec([[0x00, 0x41, 0, 0x0b,
      ...vec([idx('inc'), idx('dbl'), idx('load'), idx('div')].map(leb))]])),
    ...section(10, vec(bodies)),
  ]);
}

function wasm() {
  const e = new WebAssembly.Instance(new WebAssembly.Module(moduleBytes())).exports;
  // One call compiles `load` with the baseline compiler; calling it until V8
  // installs the optimizing tier proves both compilers emitted code that ran.
  e.load(0);
  const tiers = [];
  if (%IsLiftoffFunction(e.load)) tiers.push('liftoff');
  for (let n = 0; n < 2000 && !%IsTurboFanFunction(e.load); n++) {
    for (let i = 0; i < 2000; i++) sink = (sink + e.load((i % 4000) * 4)) | 0;
  }
  if (%IsTurboFanFunction(e.load)) tiers.push('turbofan');
  emit('wasm.tiers', tiers.join(','));

  const counts = new Map();
  const trap = (fn) => {
    try {
      return fn();
    } catch (err) {
      const key = `${err.constructor.name}:${err.message}`.replace(/ /g, '_');
      counts.set(key, (counts.get(key) || 0) + 1);
      return 'trap';
    }
  };
  let h = 0x811c9dc5;
  const note = (v) => {
    h = mix(h, typeof v === 'bigint' ? Number(v & 0xffffffffn)
      : v === 'trap' ? 7777 : v === undefined ? 1 : v);
  };
  for (let i = 0; i < 20000; i++) {
    const r = rnd();
    const size = e.size() * 65536;
    const near = size - 8 + (r >>> 20) % 16; // around the end of memory
    const far = (r >>> 4) % 4 === 0 ? 0xffffffff - (r >>> 24) : size + ((r >>> 4) % 0x100000);
    switch (r % 12) {
      case 0: { // aligned in-bounds store, then load back
        const a = (rnd() % (size / 4)) * 4, v = rnd() | 0;
        e.store(a, v);
        if (e.load(a) !== v) fail(`wasm load ${a} after store`);
        note(v);
        break;
      }
      case 1: note(trap(() => e.load(near))); break;
      case 2: note(trap(() => e.store(far, r))); break;
      case 3: note(trap(() => e.load8far(size - 1004 + (r >>> 24) % 8))); break;
      case 4: note(trap(() => e.sum(size - 4 * (1 + (r >>> 8) % 300), 1 + (r >>> 16) % 300))); break;
      case 5: note(trap(() => e.div(r | 0, [0, -1, 3, 0][(r >>> 8) % 4])));
        note(trap(() => e.div(-0x80000000, -1))); break;
      case 6: note(trap(() => e.trap())); break;
      case 7: note(trap(() => e.callind((r >>> 8) % 10, r & 0xffff))); break;
      case 8: note(trap(() => e.simd(size - 32 + (r >>> 8) % 24))); break;
      case 9: note(trap(() => e.fill(size - 64 + (r >>> 8) % 128, r & 0xff, 32))); break;
      case 10: note(trap(() => e.store8huge(r >>> 8, r))); break;
      case 11: note(trap(() => e.load64(near))); break;
    }
    if (i % 5000 === 4999 && e.size() < 16) note(e.grow(1));
  }
  for (let k = 0; k < 5; k++) note(trap(() => e.rec(0)));
  // Final memory contents, read back through a JavaScript view.
  const words = new Int32Array(e.mem.buffer);
  for (let i = 0; i < words.length; i += 61) h = mix(h, words[i]);
  emit('pages', e.size());
  let traps = 0;
  for (const k of [...counts.keys()].sort()) {
    emit(`trap.${k}`, counts.get(k));
    traps += counts.get(k);
  }
  emit('wasm.traps', traps);
  emit('wasm', hex(h));
}

// ---------------------------------------------------------------------------
// jit

class Shape { constructor(x) { this.x = x; } area() { return this.x; } }
class Sq extends Shape { area() { return this.x * this.x; } }
class Rect extends Shape { constructor(x, y) { super(x); this.y = y; } area() { return this.x * this.y; } }
class Tri extends Rect { area() { return (this.x * this.y) >> 1; } }
class Circ extends Shape { area() { return Math.floor(this.x * this.x * 3.14159); } }
class Ring extends Circ { constructor(x, w) { super(x); this.w = w; } area() { return super.area() - this.w; } }

function shapes(n) {
  const all = [];
  for (let i = 0; i < 64; i++) {
    const r = rnd(), x = r % 100, y = (r >>> 8) % 100;
    // Object literals with different property orders give different maps at
    // one site.
    all.push([new Shape(x), new Sq(x), new Rect(x, y), new Tri(x, y), new Circ(x), new Ring(x, y),
      { x, area() { return x + 1; } }, { y, x, area() { return y - x; } }][r % 8]);
  }
  let h = 0;
  for (let i = 0; i < n; i++) h = mix(h, all[i & 63].area());
  return h;
}

// add sees integers, then doubles, then strings, then BigInts: each change
// deoptimizes it.
function add(a, b) { return a + b; }
function deopts(n) {
  let h = 0, s = '', big = 0n;
  for (let i = 0; i < n; i++) h = mix(h, add(i, i >> 1));
  let f = 0;
  for (let i = 0; i < n; i++) f = add(f, i * 0.5);
  for (let i = 0; i < n / 50; i++) s = add(s, String.fromCharCode(97 + i % 26)).slice(-64);
  for (let i = 0; i < n / 50; i++) big = add(big, BigInt(i) * 12345678901n) % 0xffffffffffffffffn;
  h = mix(h, f | 0);
  for (let i = 0; i < s.length; i++) h = mix(h, s.charCodeAt(i));
  return mix(h, Number(big % 1000000007n));
}

// One long-running call: only on-stack replacement can optimize it.
function osr(n) {
  const a = new Float64Array(1024), b = new Int32Array(1024);
  let acc = 0;
  for (let i = 0; i < n; i++) {
    const j = i & 1023;
    a[j] = a[j] * 0.5 + Math.sqrt(j + 1) + (i % 7);
    b[j] = (b[j] ^ (i * 2654435761)) + (a[j] | 0);
    acc = (acc + b[j]) | 0;
  }
  return acc;
}

function strings(n) {
  let text = '';
  for (let i = 0; i < n; i++) {
    const r = rnd();
    text += `${r % 1000}-${(r >>> 10).toString(36)} `;
  }
  // The same regexp runs often enough to tier up from bytecode to native code.
  const re = /(\d+)-([a-z]+)(\d*)/g;
  let h = 0, m;
  for (let k = 0; k < 4; k++) {
    re.lastIndex = 0;
    while ((m = re.exec(text)) !== null) {
      h = mix(h, (m[1].length << 8) + m[2].length + (m[3] ? +m[3][0] : 0));
    }
  }
  const words = text.split(' ').filter(Boolean)
    .sort((p, q) => (p.length - q.length) || (p < q ? -1 : p > q ? 1 : 0));
  for (const w of words.slice(0, 200)) h = mix(h, w.charCodeAt(w.length - 1));
  const json = JSON.parse(JSON.stringify({ words: words.slice(0, 500), n }));
  return mix(h, json.words.join('').length);
}

function* gen(n) { for (let i = 0; i < n; i++) yield i * i; }
async function chain(n) {
  let s = 0;
  for (let i = 0; i < n; i++) s = (s + await Promise.resolve(i)) | 0;
  return s;
}

function exceptions(n) {
  let h = 0;
  const thrower = (i) => { if (i % 3 === 0) throw new RangeError(`r${i % 10}`); return i; };
  for (let i = 0; i < n; i++) {
    try { h = mix(h, thrower(i)); } catch (e) { h = mix(h, e.message.charCodeAt(1)); }
  }
  try { (function down(d) { return down(d + 1) + 1; })(0); } catch (e) {
    h = mix(h, e instanceof RangeError ? 1 : 2);
  }
  return h;
}

// Hundreds of distinct functions, each run hot enough to be compiled and then
// dropped.
function churn(n) {
  let h = 0;
  for (let k = 0; k < n; k++) {
    const f = new Function('a', 'b',
      `let s = ${k}; for (let i = 0; i < a; i++) s = (s * 31 + i + b) | 0; return s ^ ${k * 7};`);
    for (let j = 0; j < 200; j++) h = mix(h, f(40, j));
  }
  return h;
}

function collections(n) {
  const m = new Map(), set = new Set();
  for (let i = 0; i < n; i++) {
    const r = rnd();
    m.set(r % 5000, (m.get(r % 5000) || 0) + 1);
    if (r & 1) set.add(`k${r % 3000}`); else set.delete(`k${r % 3000}`);
  }
  let h = 0;
  for (const [k, v] of m) h = mix(h, k * 31 + v);
  for (const k of set) h = mix(h, k.length);
  const arr = Array.from(m.keys()).sort((a, b) => b - a);
  for (let i = 0; i < arr.length; i += 17) h = mix(h, arr[i]);
  return h;
}

async function jit() {
  const runs = [];
  for (let round = 0; round < 2; round++) {
    rs = SEED >>> 0 || 1;
    const r = {
      shapes: shapes(200000),
      deopts: deopts(60000),
      osr: osr(500000),
      strings: strings(8000),
      gen: [...gen(5000)].reduce((s, v) => (s + v) % 1000000007, 0),
      async: await chain(3000),
      exceptions: exceptions(10000),
      churn: churn(120),
      collections: collections(40000),
    };
    if (typeof gc === 'function') gc();
    runs.push(r);
  }
  for (const k of Object.keys(runs[0])) {
    for (let round = 1; round < runs.length; round++) {
      if (runs[round][k] !== runs[0][k]) {
        fail(`jit ${k} round ${round}: ${runs[round][k]}, round 0: ${runs[0][k]}`);
      }
    }
    emit(k, hex(runs[0][k]));
  }
  // The two hottest small functions in the workload: `add`, whose feedback the
  // rounds above made polymorphic and then megamorphic, and `mix`, which every
  // digest in this image runs through.
  const optimized = [
    ['add', tierUp(add, 100, () => { for (let i = 0; i < 20000; i++) sink = add(sink, 1) | 0; })],
    ['mix', tierUp(mix, 100, () => { for (let i = 0; i < 20000; i++) sink = mix(sink, i); })],
  ];
  emit('jit.optimized', optimized.filter(([, ok]) => ok).map(([n]) => n).join(','));
}

// ---------------------------------------------------------------------------
// workersToken: four worker_threads pass a numbered token through a
// SharedArrayBuffer. The owner of turn t waits (Atomics.wait) until the token
// is t, checks the payload the previous owner wrote, does JIT and allocation
// work, writes the next payload, advances the token with compareExchange and
// notifies. Midway, a worker spinning in a Wasm loop and one blocked in
// Atomics.wait are terminated, and a new ring of workers continues the turns.

// Shared layout (Int32Array): 0 token, 1 payload, 2 payload check, 3 spinning
// flag, 4 errors.
const TOKEN = 0, PAYLOAD = 1, CHECK = 2, SPIN = 3, ERRORS = 4;
const payloadFor = (s, t) => mix(mix(s | 0, t), t * 7919) | 0;
const checkFor = (s, t) => mix(payloadFor(s, t), 0x5bd1e995) | 0;

// JIT noise: polymorphic property access, closures and short-lived objects.
function noise(s, t) {
  const objs = [{ a: 1, b: 2 }, { b: 3, a: 4 }, { a: 5, c: 6, b: 7 }, [8, 9], new Map([[1, 2]])];
  let h = s ^ t;
  for (let i = 0; i < 400; i++) {
    const o = objs[(i + t) % objs.length];
    h = mix(h, (o.a | 0) + (o.b | 0) + (o.length | 0) + (o.size | 0));
    const f = (x) => x * (i | 1) + t;
    h = mix(h, f(i) | 0);
    if (i % 50 === 0) h = mix(h, JSON.stringify({ i, t }).length);
  }
  return h;
}

function workerMain() {
  const { mode, sab, k, ring, first, last } = workerData;
  const a = new Int32Array(sab);
  if (mode === 'spin') {
    // An infinite loop in Wasm: (func (loop br 0)).
    const bytes = Uint8Array.from([0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, 2, 1, 0, 7, 8,
      1, 4, 115, 112, 105, 110, 0, 0, 10, 9, 1, 7, 0, 3, 64, 12, 0, 11, 11]);
    const spin = new WebAssembly.Instance(new WebAssembly.Module(bytes)).exports.spin;
    Atomics.store(a, SPIN, 1);
    Atomics.notify(a, SPIN);
    spin();
    return;
  }
  if (mode === 'block') {
    Atomics.store(a, SPIN, 2);
    Atomics.notify(a, SPIN);
    Atomics.wait(a, SPIN, 2); // nobody wakes it; terminate must
    return;
  }
  let h = 0, turns = 0;
  for (let t = first + k; t < last; t += ring) {
    for (;;) {
      const v = Atomics.load(a, TOKEN);
      if (v === t) break;
      if (v > t) { Atomics.add(a, ERRORS, 1); break; }
      Atomics.wait(a, TOKEN, v);
    }
    if (Atomics.load(a, PAYLOAD) !== payloadFor(SEED, t)
      || Atomics.load(a, CHECK) !== checkFor(SEED, t)) Atomics.add(a, ERRORS, 1);
    h = mix(h, noise(SEED, t));
    Atomics.store(a, PAYLOAD, payloadFor(SEED, t + 1));
    Atomics.store(a, CHECK, checkFor(SEED, t + 1));
    if (Atomics.compareExchange(a, TOKEN, t, t + 1) !== t) Atomics.add(a, ERRORS, 1);
    Atomics.notify(a, TOKEN);
    turns++;
  }
  parentPort.postMessage({ h, turns });
}

function startWorker(data) {
  const w = new Worker(__filename, { workerData: data, argv: ['worker'] });
  const exited = new Promise((resolve) => w.on('exit', resolve));
  const message = new Promise((resolve, reject) => { w.on('message', resolve); w.on('error', reject); });
  return { w, exited, message };
}

async function workersToken() {
  const sab = new SharedArrayBuffer(64);
  const a = new Int32Array(sab);
  const turnsPerRing = 150;
  Atomics.store(a, TOKEN, 0);
  Atomics.store(a, PAYLOAD, payloadFor(SEED, 0));
  Atomics.store(a, CHECK, checkFor(SEED, 0));
  const results = [];
  const runRing = async (base, first, last) => {
    // Worker base+k takes turns first+k, first+k+4, ...
    const ws = [0, 1, 2, 3].map((k) => startWorker({ mode: 'ring', sab, k, ring: 4, first, last }));
    const msgs = await Promise.all(ws.map((x) => x.message));
    const codes = await Promise.all(ws.map((x) => x.exited));
    msgs.forEach((m, k) => results.push(`${base + k}:${m.turns}:${hex(m.h)}`));
    return codes;
  };
  const codes1 = await runRing(0, 0, turnsPerRing);
  emit('ring1.exits', codes1.join(','));
  emit('ring1.token', Atomics.load(a, TOKEN));

  // Terminate a worker spinning in Wasm and one blocked in Atomics.wait.
  const terms = [];
  for (const [mode, flag] of [['spin', 1], ['block', 2]]) {
    Atomics.store(a, SPIN, 0);
    const x = startWorker({ mode, sab });
    while (Atomics.load(a, SPIN) !== flag) Atomics.wait(a, SPIN, 0);
    await x.w.terminate();
    terms.push(`${mode}:${await x.exited}`);
  }
  emit('terminated', terms.join(','));

  // A replacement ring continues the token from where the first stopped.
  const codes2 = await runRing(4, turnsPerRing, 2 * turnsPerRing);
  emit('ring2.exits', codes2.join(','));
  emit('ring2.token', Atomics.load(a, TOKEN));
  emit('payload', hex(Atomics.load(a, PAYLOAD)));
  emit('errors', Atomics.load(a, ERRORS));
  let h = 0;
  for (const r of results) for (let i = 0; i < r.length; i++) h = mix(h, r.charCodeAt(i));
  emit('workers', hex(h));
  if (Atomics.load(a, ERRORS) !== 0) fail(`workersToken: ${Atomics.load(a, ERRORS)} errors`);
  if (Atomics.load(a, TOKEN) !== 2 * turnsPerRing) fail('workersToken: token did not reach the end');
}

// ---------------------------------------------------------------------------
// driver

// Each check is one [key, expected value] pair. Every value is exact: the
// counts are seeded, the digests fold scheduling-independent results, and the
// activity lines name what the runtime did rather than how much of it.
const SCENARIOS = [
  {
    name: 'wasm',
    run: wasm,
    flags: [],
    checks: [
      // Both compilers emitted code for the same function and ran it.
      ['wasm.tiers', 'liftoff,turbofan'],
      ['pages', '5'],
      // Every trap kind the module can raise, counted: the guard-region
      // faults, the arithmetic traps, `unreachable`, the indirect-call
      // signature and table checks, and the recursion that overflows the
      // JavaScript stack.
      ['trap.RangeError:Maximum_call_stack_size_exceeded', '5'],
      ['trap.RuntimeError:divide_by_zero', '811'],
      ['trap.RuntimeError:divide_result_unrepresentable', '1593'],
      ['trap.RuntimeError:memory_access_out_of_bounds', '9467'],
      ['trap.RuntimeError:null_function_or_function_signature_mismatch', '797'],
      ['trap.RuntimeError:table_index_is_out_of_bounds', '348'],
      ['trap.RuntimeError:unreachable', '1642'],
      ['wasm.traps', '14663'],
      ['wasm', '99f22844'],
    ],
  },
  {
    name: 'jit',
    run: jit,
    flags: ['--expose-gc'],
    checks: [
      ['shapes', '96740696'],
      ['deopts', '4dc341af'],
      ['osr', '4a484153'],
      ['strings', 'a180f922'],
      ['gen', '26fdccad'],
      ['async', '0044a444'],
      ['exceptions', '44bc73a9'],
      ['churn', '36372e52'],
      ['collections', '236b7977'],
      // Both probed functions reached an optimizing tier; with the optimizing
      // compiler off this line is empty and the scenario fails.
      ['jit.optimized', 'add,mix'],
    ],
  },
  {
    name: 'workersToken',
    run: workersToken,
    flags: [],
    checks: [
      ['ring1.exits', '0,0,0,0'],
      ['ring1.token', '150'],
      ['terminated', 'spin:1,block:1'],
      ['ring2.exits', '0,0,0,0'],
      ['ring2.token', '300'],
      ['payload', 'dadbc8f2'],
      ['errors', '0'],
      ['workers', 'bc578fdb'],
    ],
  },
];

// judge compares one scenario's emitted lines with its checks. An absent or
// unparsable key is a failure, never a pass.
function judge(scenario, out) {
  const emitted = new Map();
  for (const line of out.split('\n')) {
    if (line === '') continue;
    const at = line.indexOf(' ');
    if (at > 0) emitted.set(line.slice(0, at), line.slice(at + 1));
    console.log(`js.${scenario.name} ${line}`);
  }
  const bad = [];
  for (const [key, want] of scenario.checks) {
    const got = emitted.has(key) ? emitted.get(key) : undefined;
    if (got === undefined) bad.push(`${key} absent`);
    else if (got !== want) bad.push(`${key} = ${got}, want ${want}`);
  }
  return bad;
}

function drive() {
  const { spawnSync } = require('child_process');
  let passed = 0, total = 0;
  const failed = [];
  for (const scenario of SCENARIOS) {
    // Every process parses this file, so --allow-natives-syntax is not
    // optional; a scenario adds only the flags its own work needs.
    const child = spawnSync(process.execPath,
      ['--allow-natives-syntax', ...scenario.flags, __filename, 'scenario', scenario.name],
      { encoding: 'utf8', maxBuffer: 1 << 24 });
    const bad = judge(scenario, child.stdout || '');
    if (child.status !== 0) {
      bad.push(`child: status ${child.status} signal ${child.signal}, ${(child.stderr || '').trim()}`);
    }
    total += scenario.checks.length;
    if (bad.length === 0) {
      passed++;
      console.log(`SCENARIO js.${scenario.name}: PASS (${scenario.checks.length} checks)`);
      continue;
    }
    failed.push(scenario.name);
    console.log(`SCENARIO js.${scenario.name}: FAIL ${bad.join('; ')}`);
  }
  if (failed.length > 0) {
    console.log(`RESULT fail jsruntime: ${passed} of ${SCENARIOS.length} scenarios, ${total} checks, failed ${failed.join(',')}`);
    return 1;
  }
  console.log(`RESULT pass jsruntime: ${passed} of ${SCENARIOS.length} scenarios, ${total} checks`);
  return 0;
}

async function main() {
  const [mode, which] = process.argv.slice(2);
  rs = SEED >>> 0 || 1;
  if (mode === undefined) {
    process.exit(drive());
  }
  if (mode !== 'scenario') fail('usage: jsruntime.js | jsruntime.js scenario NAME');
  const scenario = SCENARIOS.find((s) => s.name === which);
  if (!scenario) fail(`unknown scenario ${which}`);
  await scenario.run();
}

if (isMainThread) main().catch((e) => fail(String((e && e.stack) || e).split('\n')[0]));
else workerMain();
