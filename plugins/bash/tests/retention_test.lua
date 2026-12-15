local function slurp(p)
  local f = assert(io.open(p)); local s = f:read("a"); f:close(); return s
end

-- extract a top-level `function` / `local function` block, ending at col-0 `end`
local function extract_block(src, header)
  local start = assert(src:find(header, 1, true), "missing " .. header)
  local pos = start
  while true do
    local nl = assert(src:find("\n", pos, true), "unterminated " .. header)
    if src:sub(nl + 1, nl + 3) == "end" and (nl + 4 > #src or src:sub(nl + 4, nl + 4) == "\n") then
      return src:sub(start, nl + 3)
    end
    pos = nl + 1
  end
end

local fails = 0
local function check(name, cond, detail)
  if not cond then fails = fails + 1; io.write("FAIL ", name, detail and (": " .. detail) or "", "\n")
  else io.write("ok   ", name, "\n") end
end

local function seq(n, f)
  local t = {}
  for i = 1, n do t[i] = f(i) end
  return t
end

-- ---- predicate (bash_log.files_to_delete) ----
local blog = slurp("plugins/bash/bash_log.lua")
local pred_src = extract_block(blog, "function M.files_to_delete")
local M = {}
assert(load(pred_src, "files_to_delete", "t", { M = M, table = table, type = type, math = math, tostring = tostring }))()
local files_to_delete = M.files_to_delete

check("under cap keeps all", #files_to_delete(seq(10, function(i) return {name="f"..i..".log", mtime=i, size=1} end), 64) == 0)
check("at cap keeps all", #files_to_delete(seq(64, function(i) return {name="f"..i..".log", mtime=i, size=1} end), 64) == 0)
local input = seq(100, function(i) return {name=("f%03d.log"):format(i), mtime=i, size=1} end)
local del = files_to_delete(input, 64)
table.sort(del)
check("over cap deletes n-keep", #del == 36, tostring(#del))
check("over cap deletes oldest", del[1] == "f001.log" and del[36] == "f036.log", del[1] .. ".." .. del[36])
check("input not mutated", input[1].name == "f001.log" and #input == 100)
local d2 = files_to_delete({
  {name="has-old.log", mtime=1, size=999},
  {name="has-new.log", mtime=50, size=1},
  {name="no-a.log", size=100},
  {name="no-b.log", size=200},
}, 2)
table.sort(d2)
check("mtime beats missing, missing drop by size", #d2 == 2 and d2[1] == "no-a.log" and d2[2] == "no-b.log", table.concat(d2, ","))
-- comparator: mtime-present ranks above missing, so both deletes are the
-- no-mtime files (size desc keeps no-b over no-a within the missing tier
-- only when one slot remains; here both drop). Tie-break intent preserved
-- by the size-fallback case below.
-- outranks a missing one regardless of size, per the comparator above.
local d3 = files_to_delete({
  {name="b.log", size=5}, {name="a.log", size=5}, {name="big.log", size=9}, {name="c.log", size=1},
}, 2)
table.sort(d3)
check("size fallback then name", #d3 == 2 and d3[1] == "a.log" and d3[2] == "c.log", table.concat(d3, ","))
local d4a = files_to_delete(input, 64)
local d4b = files_to_delete(input, 64)
table.sort(d4a); table.sort(d4b)
check("deterministic", table.concat(d4a, ",") == table.concat(d4b, ","))
local d5 = files_to_delete({
  {name="s1.log", mtime=10, size=1}, {name="s2.log", mtime=10, size=50}, {name="s3.log", mtime=5, size=999},
}, 2)
local names = {}
for _, n in ipairs(d5) do names[#names+1] = n end
check("equal mtime -> size desc", #names == 1 and names[1] == "s3.log", table.concat(names, ","))
-- keep set is {s2(mtime 10 size 50), s1(mtime 10 size 1)}: s3 (mtime 5) is
-- oldest and drops first despite its size; equal-mtime size-desc orders s2>s1.

-- ---- sweep (init.lua) ----
local init = slurp("plugins/bash/init.lua")
local sweep_src = extract_block(init, "local function sweep_log_dir(")
local warn_src = extract_block(init, "local function warn_sweep_failed(")

local fake = { entries = {}, warns = {}, removed = {}, rm_error = nil, dir_error = nil }
local maki = {
  fs = {
    joinpath = function(d, n) return d .. "/" .. n end,
    basename = function(p) return p:match("[^/]+$") end,
    dir = function(d)
      if fake.dir_error then return nil, fake.dir_error end
      local t = {}
      for _, e in ipairs(fake.entries) do t[#t+1] = { e.name, e.type or "file" } end
      return t
    end,
    metadata = function(p)
      local name = p:match("[^/]+$")
      for _, e in ipairs(fake.entries) do
        if e.name == name then
          if e.gone then return nil, nil end
          if e.type == "directory" then return { size = 0, is_file = false, is_dir = true } end
          return { size = e.size or 0, is_file = true, is_dir = false, mtime = e.mtime }
        end
      end
      return nil
    end,
    rm = function(p)
      if fake.rm_error then return nil, fake.rm_error end
      fake.removed[#fake.removed + 1] = p:match("[^/]+$")
      return true
    end,
  },
  log = { warn = function(msg) fake.warns[#fake.warns + 1] = msg end },
}
local bash_log = { files_to_delete = files_to_delete, active_paths = {} }
local env = { maki = maki, bash_log = bash_log, LOG_RETAIN_FILES = 64, table = table, ipairs = ipairs, tostring = tostring }
local chunk = "local sweep_failures = 0\n" .. sweep_src .. "\n" .. warn_src .. "\nreturn sweep_log_dir, warn_sweep_failed"
local sweep_log_dir, warn_sweep_failed = assert(load(chunk, "sweep", "t", env))()

-- 80 old logs + a rotated + the just-opened pair + junk that must be kept
fake.entries = {}
for i = 1, 80 do fake.entries[#fake.entries + 1] = { name = ("call%03d.log"):format(i), mtime = i, size = i } end
fake.entries[#fake.entries + 1] = { name = "call001.log.1", mtime = 0.5, size = 1 }
fake.entries[#fake.entries + 1] = { name = "opened.log", mtime = 1000, size = 0 }
fake.entries[#fake.entries + 1] = { name = "opened.log.1", mtime = 999, size = 5 }
fake.entries[#fake.entries + 1] = { name = "notes.txt", mtime = 999, size = 5 }
fake.entries[#fake.entries + 1] = { name = "dir.log", type = "directory" }
fake.removed = {}
local err = sweep_log_dir("/bash", "/bash/opened.log")
check("sweep returns no error", err == nil, tostring(err))
check("sweep drops n-64", #fake.removed == 17, tostring(#fake.removed))
local not_removed = {}
for _, n in ipairs(fake.removed) do not_removed[n] = true end
check("opened log never removed", not not_removed["opened.log"])
check("opened rotation never removed", not not_removed["opened.log.1"])
check("non-log and dir never removed", not not_removed["notes.txt"] and not not_removed["dir.log"])
check("oldest dropped", not_removed["call001.log.1"] and not_removed["call001.log"] and not_removed["call002.log"])
check("newest kept", not not_removed["call080.log"])
-- dir listing error -> message
fake.dir_error = "boom"
check("dir error becomes message", sweep_log_dir("/bash", "/bash/opened.log") == "boom")
fake.dir_error = nil
-- rm failure -> message
fake.rm_error = "denied"
fake.entries = seq(70, function(i) return { name = ("z%03d.log"):format(i), mtime = i, size = 1 } end)
check("rm error becomes message", sweep_log_dir("/bash", "/bash/opened.log") == "denied")
fake.rm_error = nil
-- warn throttle: first failure, then one in a hundred
fake.warns = {}
warn_sweep_failed("a"); for _ = 1, 98 do warn_sweep_failed("x") end
check("warn on first only", #fake.warns == 1, tostring(#fake.warns))
warn_sweep_failed("b")
check("warn on hundredth", #fake.warns == 2, tostring(#fake.warns))

-- a live log (path in active_paths) outside the newest 64 must survive:
-- deleting it mid-run loses the earlier output of a still-running call.
bash_log.active_paths["/bash/call001.log"] = true
fake.removed = {}
sweep_log_dir("/bash", "/bash/opened.log")
local live_removed = {}
for _, n in ipairs(fake.removed) do live_removed[n] = true end
check("live log is never swept", not live_removed["call001.log"])
check("live log rotation is never swept", not live_removed["call001.log.1"])
bash_log.active_paths["/bash/call001.log"] = nil

-- A file that becomes active between the listing and the unlink must survive:
-- the sweep only re-checks the live set, not the stat it already took.
do
  -- Simulate a concurrent open registering the path while the sweep is
  -- between its listing-time is_active check and its rm.
  local meta_orig = maki.fs.metadata
  maki.fs.metadata = function(p)
    local name = p:match("[^/]+$")
    if name == "call010.log" then
      bash_log.active_paths["/bash/call010.log"] = true
    end
    return meta_orig(p)
  end
  fake.removed = {}
  sweep_log_dir("/bash", "/bash/opened.log")
  local mid_removed = {}
  for _, n in ipairs(fake.removed) do mid_removed[n] = true end
  check("concurrent-open live log survives sweep", not mid_removed["call010.log"])
  bash_log.active_paths["/bash/call010.log"] = nil
  maki.fs.metadata = meta_orig
end

-- M.open must register the path before creating the file, so a concurrent
-- sweep cannot unlink a fresh log that has not been registered yet.
do
  local blog2 = slurp("plugins/bash/bash_log.lua")
  local open_src = extract_block(blog2, "function M.open(")
  local reg_pos = open_src:find("M.active_paths%[path%] =", 1, false)
  local mkdir_pos = open_src:find("maki%.fs%.mkdir", 1, false)
  local write_pos = open_src:find("maki%.fs%.write%(path", 1, false)
  check("M.open registers before mkdir", reg_pos ~= nil and mkdir_pos ~= nil and reg_pos < mkdir_pos)
  check("M.open registers before write", reg_pos ~= nil and write_pos ~= nil and reg_pos < write_pos)
  check("M.open unregisters on mkdir failure", open_src:find("M.release", 1, true) ~= nil)
end

-- sweep must re-check the live set immediately before each unlink.
do
  local init2 = slurp("plugins/bash/init.lua")
  local sweep_src2 = extract_block(init2, "local function sweep_log_dir(")
  check("sweep re-checks is_active before rm", sweep_src2:find("if not is_active%(full%) then", 1, false) ~= nil)
end

do
  local init2 = slurp("plugins/bash/init.lua")
  -- simulate the cancel hook body we rely on: drain + release when log present.
  local has_release = init2:find("bash_log.release(log)", 1, true) ~= nil
  check("cancel hook releases active log path", has_release)
  local cancel_block = init2:match("maki%.async%.on_cancel%(%s*function%([^)]+%)(.-)end%)")
  check("cancel hook releases", cancel_block and cancel_block:find("release", 1, true) ~= nil)
  check("cancel hook does not yield on drain", not (cancel_block and cancel_block:find("log:drain()", 1, true)))
  check("cancel hook guards finishing", cancel_block and cancel_block:find("finishing", 1, true) ~= nil)
  local finish_block = init2:match("local function finish%([^)]+%)(.-)ctx:finish%(")
  check("finish hook releases after drain", finish_block and finish_block:find("bash_log.release%(log%)", 1, false) ~= nil)
end

-- A log opened after finish/cancel (suspended open, or a late capture) must
-- not stay registered forever: nobody releases it again.
do
  local init3 = slurp("plugins/bash/init.lua")
  local open_block = init3:match("local function open_log%(.-local function use_tail")
  check("open_log releases when already finishing",
    open_block and open_block:find("FINISHED_ERR", 1, true) ~= nil)
  check("open_log guards on finishing/finished",
    open_block and open_block:find("finishing", 1, true) ~= nil and open_block:find("finished", 1, true) ~= nil)
  local capture_block = init3:match("local function capture%(.-local function final_output")
  check("capture does not open a log once finishing",
    capture_block and capture_block:find("finishing", 1, true) ~= nil and capture_block:find("open_log", 1, true) ~= nil)
end

-- r174-h: the guard above runs before bash_log.open, but the open yields
-- (mkdir/write). finish/cancel can complete inside that window having seen
-- no log, so the late registration must be dropped after the open returns:
-- kept, it makes the file unsweepable for the rest of the session.
do
  local init4 = slurp("plugins/bash/init.lua")
  local open_src = init4:match("(local function open_log%(.-%-%- Swaps)")
  assert(open_src, "open_log not found")

  local function run_open(race)
    local active = {}
    local fake_log = { path = "/bash/late.log", pushed = {} }
    function fake_log:push(text) self.pushed[#self.pushed + 1] = text end
    local env
    env = {
      finishing = false,
      finished = false,
      log = nil,
      log_err = nil,
      FINISHED_ERR = "call finished",
      NO_SESSION_ERR = "no session",
      log_gate = { acquire = function() return { release = function() end } end },
      ctx = { session_id = function() return "s1" end },
      log_path = function() return "/bash/late.log" end,
      bash_log = {
        open = function(path)
          active[path] = (active[path] or 0) + 1
          if race then
            -- finish ran to completion during the open's yields: it saw no
            -- log and released nothing.
            env.finishing = true
            env.finished = true
          end
          return fake_log
        end,
        release = function(log)
          local n = active[log.path]
          if type(n) == "number" and n > 1 then
            active[log.path] = n - 1
          else
            active[log.path] = nil
          end
        end,
      },
      log_open_count = 0,
      LOG_SWEEP_EVERY_OPENS = 16,
      sweep_log_dir = function() return nil end,
      warn_sweep_failed = function() end,
      collected = { newest = function() return { "hello" } end },
      opts = { background_log_bytes = 1024 },
      LOG_MAX_BYTES_CEILING = 4096,
      maki = { fs = { dirname = function(p) return p:match("^(.*)/[^/]*$") end } },
      table = table,
      math = math,
      type = type,
      pcall = pcall,
      tostring = tostring,
    }
    local open_log = assert(load(open_src .. "\nreturn open_log", "open_log", "t", env))()
    return open_log(), env, active, fake_log
  end

  local ok, env, active, fake_log = run_open(false)
  check("open adopts the log while running", ok == true and env.log == fake_log and env.log_err == nil)
  check("open seeds the log with collected lines", #fake_log.pushed == 1 and fake_log.pushed[1] == "hello\n")
  check("open keeps the registration while running", active["/bash/late.log"] == 1)

  local ok2, env2, active2, fake_log2 = run_open(true)
  check("open after finish reports not-opened", ok2 == false)
  check("open after finish does not adopt the log", env2.log == nil)
  check("open after finish reports FINISHED_ERR", env2.log_err == "call finished")
  check("open after finish releases the registration", active2["/bash/late.log"] == nil)
  check("open after finish writes nothing", #fake_log2.pushed == 0)
end

-- Two opens of one path (colliding call ids) share the registration: the
-- first release must not unprotect the second live log.
do
  local blog3 = slurp("plugins/bash/bash_log.lua")
  local release_src = extract_block(blog3, "function M.release(")
  check("release decrements a shared registration",
    release_src:find("active_paths", 1, true) ~= nil and (release_src:find("%- 1", 1, false) ~= nil or release_src:find("count", 1, true) ~= nil))
end


-- Non-finite keep / bad stat fields (r172): fractional/negative keep indexed
-- nil .name, NaN keep deleted nothing, string mtime aborted the comparator.
do
  local five = seq(5, function(i) return {name="f"..i..".log", mtime=i, size=1} end)
  check("keep=inf deletes nothing", #files_to_delete(five, math.huge) == 0)
  check("keep=NaN deletes all (fail-closed to 0 keep)", #files_to_delete(five, 0/0) == 5)
  check("keep=-1 deletes all without nil index", #files_to_delete(five, -1) == 5)
  local d25 = files_to_delete(five, 2.5)
  check("keep=2.5 floors to 2", #d25 == 3, tostring(#d25))
  check("keep=string does not raise", #files_to_delete(five, "2") == 5)
  check("files=nil does not raise", #files_to_delete(nil, 2) == 0)
  local dnan = files_to_delete({
    {name="a.log", mtime=0/0, size=1},
    {name="b.log", mtime=1, size=1},
    {name="c.log", mtime=2, size=1},
  }, 1)
  check("NaN mtime sorts as timeless, no raise", #dnan == 2)
  local dstr = files_to_delete({
    {name="a.log", mtime="x", size=1},
    {name="b.log", mtime=1, size=1},
    {name="c.log", mtime=2, size=1},
  }, 1)
  check("string mtime does not abort sweep", #dstr == 2)
  local dnoname = files_to_delete({
    {mtime=1, size=1},
    {name="b.log", mtime=2, size=1},
    {name="c.log", mtime=3, size=1},
  }, 1)
  check("nameless entry skipped, no nil name returned", #dnoname == 1 and dnoname[1] == "b.log")
end

io.write(fails == 0 and "\nALL PASS\n" or ("\n" .. fails .. " FAILED\n"))
os.exit(fails == 0 and 0 or 1)
