<<<<<<< HEAD
-- LuaJIT probes for the PV translator: trace recording, side exits, side
-- traces and stitching with the hot thresholds lowered so traces form, exit
-- and link constantly; jit.flush() discarding every trace while loops keep
-- running; a machine-code area of a few kilobytes that fills, is flushed
-- and refills over freed code; and the FFI's typed arrays, 64-bit integers,
-- structs, C calls and the machine-code callback slot that libc's qsort
-- calls back into Lua through.
||||||| 5b21c59f6
-- LuaJIT probes for the PV translator, ported from the retired DynamoRIO
-- language corpus: trace recording, side exits, side traces and stitching with
-- the hot thresholds lowered so traces form, exit and link constantly;
-- jit.flush() discarding every trace while loops keep running; a machine-code
-- area of a few kilobytes that fills, is flushed and refills over freed code;
-- and the FFI's typed arrays, 64-bit integers, structs, C calls and the
-- machine-code callback slot that libc's qsort calls back into Lua through.
=======
-- LuaJIT probes for the PV translator: trace recording, side exits, side traces and stitching with
-- the hot thresholds lowered so traces form, exit and link constantly;
-- jit.flush() discarding every trace while loops keep running; a machine-code
-- area of a few kilobytes that fills, is flushed and refills over freed code;
-- and the FFI's typed arrays, 64-bit integers, structs, C calls and the
-- machine-code callback slot that libc's qsort calls back into Lua through.
>>>>>>> origin/fix/drop-test-headers
--
-- There is no untranslated control run on the application path, so the image
-- judges itself twice over. Inside a scenario every suite runs in four modes
-- (interpreter, JIT, hot thresholds with constant flushing, tiny mcode area)
-- and every value a mode produces must equal the interpreter's. Across
-- scenarios the driver (no arguments) runs each one in its own child process
-- and compares each emitted value with the expectation in SCENARIOS, so a run
-- whose compiler never fired fails the trace floors instead of passing quietly.
--
-- Usage: luaruntime.lua | luaruntime.lua scenario NAME

local bit = require("bit")
local ffi = require("ffi")
local jutil = require("jit.util")
local bxor, lshift, tobit = bit.bxor, bit.lshift, bit.tobit

-- One fixed seed keeps every expected value a property of this source.
local SEED = 1588635010

-- FNV-1a step on 32-bit values: h * 16777619 written as exact shifts and adds.
local function mix(h, x)
  h = bxor(h, tobit(x))
  return tobit(lshift(h, 24) + lshift(h, 8) + lshift(h, 7) + lshift(h, 4) + lshift(h, 1) + h)
end

local function emit(k, v)
  io.write(k, " ", tostring(v), "\n")
end
local function fail(msg)
  io.write("FAIL ", msg, "\n")
  io.stdout:flush()
  os.exit(1)
end
local function hex(h) return bit.tohex(h) end

-- Trace events, counted for the whole child: how many traces the compiler
-- finished, abandoned and threw away. The compiler calls this from inside
-- itself, which is what jit.v and jit.dump do.
local traced = { stop = 0, abort = 0, flush = 0, start = 0 }
jit.attach(function(what)
  traced[what] = (traced[what] or 0) + 1
end, "trace")

-- Traces still installed right now. Trace numbers are reused after a flush, so
-- this is a snapshot and never a total.
local function liveTraces()
  local n = 0
  for i = 1, 2000 do
    if jutil.traceinfo(i) then n = n + 1 end
  end
  return n
end

-- The per-iteration hook: in the flushing mode it throws away every trace now
-- and then, so the loop it was called from keeps running over freed code.
local flushing = false
local function tick(i)
  if flushing and i % 997 == 0 then jit.flush() end
end

-- ---------------------------------------------------------------------------
-- trace

local function branchy(n, k)
  local s = 0
  for i = 1, n do
    if i % k == 0 then s = s - i elseif i % 3 == 1 then s = s + 2 * i else s = s + i end
    tick(i)
  end
  return s
end

-- Values of changing types at one site: every type guard has a side exit and a
-- side trace.
local function poly(vals, n)
  local acc = 0
  for i = 1, n do
    local v = vals[i % #vals + 1]
    local t = type(v)
    if t == "number" then acc = acc + v
    elseif t == "string" then acc = acc + #v
    elseif t == "table" then acc = acc + (v.x or 0) + #v
    elseif t == "boolean" then acc = acc + (v and 1 or 2)
    else acc = acc + 3 end
    acc = acc % 1000000007
    tick(i)
  end
  return acc
end

local function fib(n) if n < 2 then return n end return fib(n - 1) + fib(n - 2) end

local function closures(n)
  local fs = {}
  for k = 1, 16 do
    local c = k
    fs[k] = function(x) c = (c * 7 + x) % 65521 return c end
  end
  local s = 0
  for i = 1, n do
    s = (s + fs[i % 16 + 1](i)) % 1000000007
    tick(i)
  end
  return s
end

-- String fast functions, some compiled and some stitched around.
local function strings(n, r)
  local parts, h = {}, 0
  for i = 1, n do
    r = (r * 1103515245 + 12345) % 2147483648
    local s = string.format("%d:%s", r % 1000, string.char(97 + r % 26, 97 + math.floor(r / 26) % 26))
    parts[#parts + 1] = s
    h = mix(h, s:byte(1) + #s * 256)
    if i % 50 == 0 then
      local joined = table.concat(parts, ",")
      local count = 0
      for a, b in joined:gmatch("(%d+):(%a+)") do count = count + #a + #b end
      h = mix(h, count)
      h = mix(h, #joined:gsub("%d", "") + joined:find(":", 1, true))
      parts = {}
    end
    tick(i)
  end
  return h
end

local function tables(n, r)
  local t, arr = {}, {}
  for i = 1, n do
    r = (r * 1103515245 + 12345) % 2147483648
    local k = r % 3000
    t["k" .. k] = (t["k" .. k] or 0) + 1
    if r % 4 == 0 then arr[#arr + 1] = k elseif #arr > 0 and r % 4 == 1 then table.remove(arr) end
    tick(i)
  end
  local keys = {}
  for k in pairs(t) do keys[#keys + 1] = k end
  table.sort(keys)
  local h = #arr
  for i = 1, #keys do h = mix(h, #keys[i] * 31 + t[keys[i]]) end
  table.sort(arr, function(a, b) return a > b end)
  for i = 1, #arr, 7 do h = mix(h, arr[i]) end
  return h
end

-- Doubles only: every step is one IEEE multiply, add or square root, so the
-- result is the same on both architectures and in every mode. LuaJIT does not
-- contract a multiply and an add into one instruction unless asked, and the
-- interpreter comparison below would catch it if it did.
local function floats(n)
  local x, s = 0.5, 0
  for i = 1, n do
    x = x * 1.0000001 + math.sqrt(i % 100) * 1e-3
    if x > 1e3 then x = x - 1e3 end
    s = s + math.floor(x * 1024) % 4096
    tick(i)
  end
  return s
end

local function traceSuite(sd)
  local vals = { 1, 2.5, "abc", { x = 3, 1, 2 }, true, false, 7, "z", {}, 4 }
  return {
    branchy = branchy(30000, 7),
    poly = poly(vals, 30000),
    fib = fib(21),
    closures = closures(30000),
    strings = strings(3000, sd),
    tables = tables(15000, sd),
    floats = floats(30000),
  }
end

-- ---------------------------------------------------------------------------
-- ffi

ffi.cdef [[
typedef struct { double x, y; int32_t tag; uint8_t flags[3]; } fz_pt;
void qsort(void *base, size_t nmemb, size_t size, int (*compar)(const void *, const void *));
size_t strlen(const char *s);
int memcmp(const void *a, const void *b, size_t n);
]]

local function ffiSuite(sd)
  local n = 8000
  local a = ffi.new("int32_t[?]", n)
  local r = sd
  for i = 0, n - 1 do
    r = (r * 1103515245 + 12345) % 2147483648
    a[i] = r - 1073741824
  end
  local s64 = 0LL
  for i = 0, n - 1 do s64 = s64 + a[i] * 3LL; tick(i) end
  local u = 0xfedcba9876543210ULL
  for i = 1, 8000 do u = u * 6364136223846793005ULL + 1442695040888963407ULL; tick(i) end

  local pts = ffi.new("fz_pt[?]", 1000)
  local acc = 0
  for i = 0, 30000 - 1 do
    local p = pts[i % 1000]
    p.x = p.x + i % 13
    p.y = p.y * 0.5 + p.x
    p.tag = bxor(p.tag, i)
    p.flags[i % 3] = p.flags[i % 3] + 1
    acc = (acc + p.tag + p.flags[0]) % 1000000007
    tick(i)
  end
  local ph = 0
  for i = 0, 999 do ph = mix(ph, math.floor(pts[i].y) + pts[i].tag + pts[i].flags[1]) end

  -- qsort calls back into Lua through a machine-code callback slot.
  local copy = ffi.new("int32_t[?]", 4000)
  ffi.copy(copy, a, 4000 * 4)
  local comparisons = 0
  local cb = ffi.cast("int (*)(const void *, const void *)", function(p, q)
    comparisons = comparisons + 1
    local x, y = ffi.cast("const int32_t *", p)[0], ffi.cast("const int32_t *", q)[0]
    return x < y and -1 or (x > y and 1 or 0)
  end)
  ffi.C.qsort(copy, 4000, 4, cb)
  cb:free()
  local sh = 0
  for i = 1, 3999 do
    if copy[i - 1] > copy[i] then fail("qsort order at " .. i) end
    if i % 13 == 0 then sh = mix(sh, copy[i]) end
  end

  local buf = ffi.new("char[64]")
  local lh, calls = 0, 0
  for i = 1, 1500 do
    ffi.fill(buf, 64, 0)
    ffi.copy(buf, "seed" .. (i * 7919 % 100000))
    -- memcmp promises only the sign: libc paths can return different magnitudes
    -- for identical bytes at different addresses, even in the same process.
    local cmp = ffi.C.memcmp(buf, "seed1", 5)
    local order = cmp < 0 and -1 or (cmp > 0 and 1 or 0)
    lh = mix(lh, tonumber(ffi.C.strlen(buf)) + order)
    lh = mix(lh, #ffi.string(buf, 6))
    calls = calls + 2
    tick(i)
  end
  return {
    sum64 = tostring(s64), lcg64 = tostring(u), points = hex(ph) .. "/" .. acc,
    qsort = hex(sh), cstrings = hex(lh), ccalls = calls, callbacks = comparisons,
  }
end

-- ---------------------------------------------------------------------------
-- scenarios

local MODES = {
  { "interp", function() jit.off(); jit.flush() end },
  { "jit", function() jit.on() end },
  -- Traces start and side traces attach after one hot loop or exit; tick
  -- flushes them while the loop that recorded them is still running.
  { "hot", function() jit.on(); jit.opt.start("hotloop=1", "hotexit=1", "tryside=1") end, true },
  -- A machine-code area of a few kilobytes fills up and is flushed and reused.
  { "tinymcode", function() jit.on(); jit.opt.start("hotloop=2", "hotexit=2", "sizemcode=4", "maxmcode=16") end },
}

-- Runs `suite` in each mode and requires every mode to agree with the
-- interpreter, then emits the agreed values and what the compiler did.
local function runSuite(name, suite)
  local ref, live = nil, 0
  for _, m in ipairs(MODES) do
    m[2]()
    flushing = m[3] or false
    local res = suite(SEED % 2147483647 + 1)
    if m[1] == "jit" then live = liveTraces() end
    jit.flush()
    if not ref then
      ref = res
    else
      for k, v in pairs(ref) do
        if res[k] ~= v then
          fail(string.format("%s mode %s: %s, interpreter %s", k, m[1], tostring(res[k]), tostring(v)))
        end
      end
    end
  end
  local keys = {}
  for k in pairs(ref) do keys[#keys + 1] = k end
  table.sort(keys)
  for _, k in ipairs(keys) do emit(name .. "." .. k, ref[k]) end
  emit("jit.status", (select(1, jit.status())) and "jit" or "off")
  emit("trace.stops", traced.stop)
  emit("trace.aborts", traced.abort)
  emit("trace.flushes", traced.flush)
  emit("trace.live", live)
end

-- Each check is a [key, expectation] pair. A number is exact; {min = n} is an
-- activity floor, used where the count is a property of one compiler backend
-- rather than of the program.
local SCENARIOS = {
  {
    name = "trace",
    run = function() runSuite("trace", traceSuite) end,
    checks = {
      { "trace.branchy", "450015001" },
      { "trace.closures", "984401240" },
      { "trace.fib", "10946" },
      { "trace.floats", "61240454" },
      { "trace.poly", "79500" },
      { "trace.strings", "927559650" },
      { "trace.tables", "700895367" },
      { "jit.status", "jit" },
      -- How many traces the compiler finished and how many it still had
      -- installed are properties of one backend: arm64 finished 1011 and kept
      -- 73, x86-64 finished 1016 and kept 51. The floors only have to fail a
      -- run whose compiler never fired, where every one of these is zero.
      { "trace.stops", { min = 400 } },
      { "trace.live", { min = 20 } },
      -- How often this source threw the traces away is the program's own
      -- doing, so it is exact.
      { "trace.flushes", "143" },
    },
  },
  {
    name = "ffi",
    run = function() runSuite("ffi", ffiSuite) end,
    checks = {
      { "ffi.sum64", "-185072544276LL" },
      { "ffi.lcg64", "12914695659987566160ULL" },
      { "ffi.points", "18e27caa/272044886" },
      { "ffi.qsort", "499883f0" },
      { "ffi.cstrings", "2b78462a" },
      -- Calls out to libc, counted by this source, and comparisons libc's
      -- qsort made through the machine-code callback slot. A correct sort of
      -- 4000 elements cannot ask fewer than 3999 questions; how many more it
      -- asks is libc's business, and both architectures' musl asked 113827.
      { "ffi.ccalls", "3000" },
      { "ffi.callbacks", { min = 3999 } },
      { "jit.status", "jit" },
      { "trace.stops", { min = 80 } },
      { "trace.live", { min = 5 } },
      { "trace.flushes", "54" },
    },
  },
}

-- ---------------------------------------------------------------------------
-- driver

local function quoted(s) return "'" .. s:gsub("'", "'\\''") .. "'" end

local function slurp(path)
  local f = io.open(path, "r")
  if not f then return "" end
  local text = f:read("*a")
  f:close()
  return text
end

-- judge compares one scenario's emitted lines with its checks. An absent key
-- is a failure, never a pass.
local function judge(scenario, out)
  local emitted = {}
  for line in out:gmatch("[^\n]+") do
    local key, value = line:match("^(%S+) (.*)$")
    if key then emitted[key] = value end
    io.write("lua.", scenario.name, " ", line, "\n")
  end
  local bad = {}
  for _, check in ipairs(scenario.checks) do
    local key, want = check[1], check[2]
    local got = emitted[key]
    if got == nil then
      bad[#bad + 1] = key .. " absent"
    elseif type(want) == "table" then
      local n = tonumber(got)
      if not n or n < want.min then
        bad[#bad + 1] = string.format("%s = %s, want at least %d", key, got, want.min)
      end
    elseif got ~= want then
      bad[#bad + 1] = string.format("%s = %s, want %s", key, got, want)
    end
  end
  return bad
end

local function drive()
  local exe, script = arg[-1] or "luajit", arg[0]
  local passed, total, failed = 0, 0, {}
  for _, scenario in ipairs(SCENARIOS) do
    local out, err, st = "/tmp/lua-out", "/tmp/lua-err", "/tmp/lua-status"
    os.execute(string.format("%s %s scenario %s >%s 2>%s; echo $? >%s",
      quoted(exe), quoted(script), quoted(scenario.name), quoted(out), quoted(err), quoted(st)))
    local bad = judge(scenario, slurp(out))
    local status = tonumber(slurp(st):match("%d+") or "")
    if status ~= 0 then
      bad[#bad + 1] = string.format("child: status %s, %s",
        tostring(status), (slurp(err):gsub("%s+$", "")))
    end
    total = total + #scenario.checks
    if #bad == 0 then
      passed = passed + 1
      io.write(string.format("SCENARIO lua.%s: PASS (%d checks)\n", scenario.name, #scenario.checks))
    else
      failed[#failed + 1] = scenario.name
      io.write(string.format("SCENARIO lua.%s: FAIL %s\n", scenario.name, table.concat(bad, "; ")))
    end
  end
  if #failed > 0 then
    io.write(string.format("RESULT fail luaruntime: %d of %d scenarios, %d checks, failed %s\n",
      passed, #SCENARIOS, total, table.concat(failed, ",")))
    return 1
  end
  io.write(string.format("RESULT pass luaruntime: %d of %d scenarios, %d checks\n",
    passed, #SCENARIOS, total))
  return 0
end

local mode, which = arg[1], arg[2]
if mode == nil then
  io.stdout:setvbuf("line")
  os.exit(drive())
end
if mode ~= "scenario" then fail("usage: luaruntime.lua | luaruntime.lua scenario NAME") end
for _, scenario in ipairs(SCENARIOS) do
  if scenario.name == which then
    scenario.run()
    os.exit(0)
  end
end
fail("unknown scenario " .. tostring(which))
