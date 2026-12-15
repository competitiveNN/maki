-- Standalone harness for the task tool's timeout-arming block (LuaJIT, the
-- host runtime is Luau): a non-finite or unconvertible input.timeout is
-- dropped to nil before the arming test, which must disable the timer
-- instead of comparing nil (r174-h: `timeout_s > 0` raised
-- "attempt to compare nil with number" and failed the whole call).

local function slurp(p)
  local f = assert(io.open(p)); local s = f:read("a"); f:close(); return s
end

local fails = 0
local function check(name, cond, detail)
  if not cond then fails = fails + 1; io.write("FAIL ", name, detail and (": " .. detail) or "", "\n")
  else io.write("ok   ", name, "\n") end
end

local src = slurp("plugins/task/init.lua")
local pat = "(local timeout_s = tonumber" .. "%(input%.timeout" .. "%)" .. ".-" .. ")" .. "return Runner%.run"
local block = src:match(pat)
assert(block, "timer arming block not found")

-- Runs the extracted block with stubbed upvalues. Returns ok (the block did
-- not raise), the armed task handle (nil when no timer), and the error.
local function run_timer(input_timeout, opts)
  opts = opts or {}
  local armed
  local env = {
    input = { timeout = input_timeout },
    Runner = { allow_background = opts.allow_background ~= false, default_timeout = 60 },
    ctx = {
      tool_use_id = function() return "t1" end,
      backgrounded = function() return false end,
      background = function() return true end,
    },
    maki = {
      async = {
        spawn = function() armed = "task"; return "task" end,
        sleep = function() return true end,
      },
      log = { warn = function() end },
    },
    run_in_background = opts.run_in_background or false,
    timer = nil,
    pcall = pcall,
    math = math,
    tonumber = tonumber,
    tostring = tostring,
  }
  local chunk = assert(load(block .. "\nreturn timer", "timer_block", "t", env))
  local ok, timer = pcall(chunk)
  return ok, timer, armed
end

-- The r174-h regression: a dropped timeout must disable the timer, not raise.
local ok1, err1, armed1 = run_timer(math.huge)
check("inf timeout does not raise the handler", ok1, tostring(err1))
check("inf timeout does not arm the timer", ok1 and armed1 == nil)

local ok2, err2, armed2 = run_timer(0 / 0)
check("NaN timeout does not raise the handler", ok2, tostring(err2))
check("NaN timeout does not arm the timer", ok2 and armed2 == nil)

-- LuaJIT coerces the overflow string to inf: same dropped path.
check("overflow string coerces to inf", tonumber("1e999") == math.huge)
local ok3, err3, armed3 = run_timer("1e999")
check("overflow string timeout does not raise", ok3, tostring(err3))
check("overflow string timeout does not arm", ok3 and armed3 == nil)

local ok4, err4, armed4 = run_timer("abc")
check("unconvertible timeout does not raise", ok4, tostring(err4))
check("unconvertible timeout does not arm", ok4 and armed4 == nil)

-- Control cases: the timer arms where it should.
local ok5, timer5, armed5 = run_timer(30)
check("finite timeout arms the timer", ok5 and armed5 == "task")
check("finite timeout handle returned", ok5 and timer5 == "task")

local ok6, _, armed6 = run_timer(nil)
check("omitted timeout arms the default", ok6 and armed6 == "task")

local ok7, _, armed7 = run_timer(0)
check("zero timeout does not arm", ok7 and armed7 == nil)

local ok8, _, armed8 = run_timer(30, { run_in_background = true })
check("moved call does not arm a timer", ok8 and armed8 == nil)

local ok9, _, armed9 = run_timer(30, { allow_background = false })
check("backgrounds off does not arm", ok9 and armed9 == nil)

io.write(fails == 0 and "\nALL PASS\n" or ("\n" .. fails .. " FAILED\n"))
os.exit(fails == 0 and 0 or 1)