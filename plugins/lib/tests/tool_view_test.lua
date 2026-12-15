-- Stock-lua tests for tool_view finish-time retention. The module is Luau
-- (type annotations), so it is loaded through a small stripper first; the
-- stub `maki` covers what the view calls.
local T = { pass = 0, fail = 0 }

local function eq(actual, expected, label)
  if actual == expected then
    T.pass = T.pass + 1
  else
    T.fail = T.fail + 1
    print(string.format("  FAIL %s: got %q, expected %q", label, tostring(actual), tostring(expected)))
  end
end

local function ok(cond, label)
  if cond then
    T.pass = T.pass + 1
  else
    T.fail = T.fail + 1
    print("  FAIL " .. label .. ": condition false")
  end
end

maki = maki or {}
maki.async = { run = function(f) f() end }
maki.split = function(s, sep)
  local out = {}
  for part in (s .. sep):gmatch("(.-)" .. sep:gsub("%p", "%%%0")) do
    out[#out + 1] = part
  end
  return out
end
maki.ui = {
  buf = function() return { set_lines = function() end, on = function() end } end,
  highlight = function() return nil end,
  markdown = function() return nil end,
  terminal_size = function() return { cols = 80 } end,
}

-- Luau -> Lua subset: drop type aliases, annotations and casts, and rewrite
-- the one if-expression (stock lua has none).
local UNSYNTAX = {
  { [=[    local notice: Line? = if hidden >= 2
      then { { "... (" .. hidden .. " lines) (click to expand)", "dim" } }
      elseif hidden == 1 then self.all_lines[if self.keep == "tail" then 1 else self.ring_count + 1]
      else nil]=], [=[    local notice: Line? = nil
    if hidden >= 2 then
      notice = { { "... (" .. hidden .. " lines) (click to expand)", "dim" } }
    elseif hidden == 1 then
      local idx = self.ring_count + 1
      if self.keep == "tail" then
        idx = 1
      end
      notice = self.all_lines[idx]
    end]=] },
}

local function strip_types(src)
  for _, pair in ipairs(UNSYNTAX) do
    src = src:gsub(pair[1]:gsub("%p", "%%%0"), (pair[2]:gsub("%%", "%%%%")))
  end
  -- Whole `[export ]type Name = { ... }` blocks, brace-balanced.
  local out, pos = {}, 1
  while true do
    local s, e = src:find("%f[%a]export type %u[%w]* = {", pos)
    if not s then s, e = src:find("%f[%a]type %u[%w]* = {", pos) end
    if not s then out[#out + 1] = src:sub(pos) break end
    out[#out + 1] = src:sub(pos, s - 1)
    local depth, i = 1, e + 1
    while depth > 0 do
      local c = src:sub(i, i)
      if c == "{" then depth = depth + 1 elseif c == "}" then depth = depth - 1 end
      i = i + 1
    end
    pos = i
  end
  src = table.concat(out)
  src = src:gsub("[^\n]*export type [^\n]*\n", "")
  -- `:: T` casts, where T may be a nested `{ ... }` table type.
  local function strip_cast(s)
    local result, i = {}, 1
    while true do
      local a, b = s:find("::", i, true)
      if not a then result[#result + 1] = s:sub(i) break end
      result[#result + 1] = s:sub(i, a - 1)
      local j = b + 1
      while j <= #s and s:sub(j, j):match("%s") do j = j + 1 end
      if s:sub(j, j) == "{" then
        local depth = 0
        repeat
          local c = s:sub(j, j)
          if c == "{" then depth = depth + 1 elseif c == "}" then depth = depth - 1 end
          j = j + 1
        until depth == 0
      else
        while j <= #s and s:sub(j, j):match("[%w_%.%[%]{}|? ]") do j = j + 1 end
      end
      i = j
    end
    return table.concat(result)
  end
  local lines = {}
  for l in (src .. "\n"):gmatch("(.-)\n") do
    local stripped = strip_cast(l)
    stripped = stripped:gsub(":%s*[%w_%.%[%]{}|? ]+$", "")
    stripped = stripped:gsub(":%s*[%w_%.%[%]{}|? ]+ =", " =")
    stripped = stripped:gsub(":%s*[%w_%.%[%]{}|? ]+,", ",")
    stripped = stripped:gsub(":%s*[%w_%.%[%]{}|? ]+%)", ")")
    stripped = stripped:gsub("%)%s*:%s*[%w_%.%[%]{}|? ,\"']+", ")")
    lines[#lines + 1] = stripped
  end
  src = table.concat(lines, "\n")
  return (src:gsub("^%-%-!strict\n", ""))
end

local script_dir = debug.getinfo(1, "S").source:match("^@(.*[/\\])[^/\\]*$") or "."
local path = script_dir .. "/../maki/tool_view.lua"
local f = assert(io.open(path), "cannot open " .. path)
local source = f:read("*a")
f:close()

local chunk, err = load(strip_types(source), "tool_view", "t", _G)
if not chunk then error("compile error: " .. tostring(err)) end
local ToolView = chunk()

local function mock_buf()
  local b = { lines = nil, call_count = 0 }
  function b:set_lines(lines)
    self.lines = lines
    self.call_count = self.call_count + 1
  end
  function b:on() end
  return b
end

local function append_n(view, n)
  for i = 1, n do
    view:append("line" .. i)
  end
end

-- Finished calls keep at most retain_lines lines for expansion.
for _, keep in ipairs({ "head", "tail" }) do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, keep = keep, retain_lines = 10 })
  append_n(view, 50)
  view:finish()
  eq(#view.all_lines, 10, keep .. ": finished call retains retain_lines")
  eq(view.all_lines[1], keep == "head" and "line1" or "line41", keep .. ": first retained")
  eq(view.all_lines[10], keep == "head" and "line10" or "line50", keep .. ": last retained")
end

-- Expansion still renders the retained lines plus the omitted notice.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, keep = "head", retain_lines = 10 })
  append_n(view, 50)
  view:finish()
  view:toggle()
  eq(buf.lines[1], "line1", "expanded: first retained line")
  eq(buf.lines[10], "line10", "expanded: last retained line")
  eq(buf.lines[11][1][1], "40 lines omitted", "expanded: dropped lines are counted")
end

-- Tail keep: expansion past the shrink shows the newest lines.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, keep = "tail", retain_lines = 10 })
  append_n(view, 50)
  view:finish()
  view:toggle()
  eq(buf.lines[1], "line41", "tail expanded: oldest retained")
  eq(buf.lines[10], "line50", "tail expanded: newest")
end

-- Ring indices stay dense after the rebuild: no nil holes.
for _, keep in ipairs({ "head", "tail" }) do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 4, keep = keep, retain_lines = 10 })
  append_n(view, 50)
  view:finish()
  local holes = 0
  for i = 1, view.ring_count do
    if view.ring[i] == nil then holes = holes + 1 end
    if view.ring_map[i] == nil then holes = holes + 1 end
  end
  eq(holes, 0, keep .. ": ring and ring_map have no holes")
  ok(view.ring_count <= 4, keep .. ": ring stays within max_lines")
end

-- Live calls keep the full expansion window until finish.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, keep = "head", retain_lines = 10 })
  append_n(view, 50)
  eq(#view.all_lines, 50, "unfinished call keeps all lines")
  view:finish()
  eq(#view.all_lines, 10, "finish shrinks")
end

-- An expanded view is what the user asked for: finish keeps it whole.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, keep = "head", retain_lines = 10 })
  append_n(view, 50)
  view:toggle()
  view:finish()
  eq(#view.all_lines, 50, "expanded view survives finish")
end

-- restore_lines finishes internally, so restored views are bounded too.
do
  local lines = {}
  for i = 1, 100 do lines[i] = "l" .. i end
  local rendered = nil
  local buf = maki.ui.buf
  maki.ui.buf = function()
    return { set_lines = function(self, l) rendered = l end, on = function() end }
  end
  ToolView.restore_lines(lines, { max_lines = 3, keep = "head", retain_lines = 20 })
  maki.ui.buf = buf
  eq(#rendered, 4, "restore: ring + notice only while collapsed")
end

-- update_line must not resurrect a line dropped at finish.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, keep = "head", retain_lines = 10 })
  append_n(view, 50)
  view:finish()
  view:update_line(50, "resurrected")
  eq(view.all_lines[50], nil, "update_line past the shrink is a no-op")
  eq(#view.all_lines, 10, "update_line does not grow all_lines")
end

-- Single hidden line: after the shrink it still renders inline.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, keep = "head", retain_lines = 10 })
  append_n(view, 4)
  view:finish()
  eq(buf.lines[4], "line4", "single hidden line stays inline after shrink")
end

-- visible_count follows the rebuilt ring.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, keep = "tail", retain_lines = 10 })
  append_n(view, 50)
  view:finish()
  eq(view:visible_count(), 3, "collapsed count is the ring")
  view:toggle()
  eq(view:visible_count(), 10, "expanded count is the retained lines")
end

-- visible_count must not gain a phantom row after shrink when the retained
-- window has one line outside the ring but many lines are hidden overall.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, keep = "head", retain_lines = 4 })
  append_n(view, 50)
  view:finish()
  eq(view:visible_count(), 3, "collapsed count stays the ring when many lines are hidden")
end

-- Tail keep, single hidden line: the notice is the first retained line.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, keep = "tail", retain_lines = 10 })
  append_n(view, 4)
  view:finish()
  -- Ring holds line2..line4, so the one hidden line is line1.
  eq(buf.lines[1], "line1", "single hidden line in tail mode")
end

-- Small views are untouched.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, keep = "head", retain_lines = 10 })
  append_n(view, 5)
  view:finish()
  eq(#view.all_lines, 5, "under retain_lines: nothing dropped")
end


-- max_expand_lines smaller than max: collapsed notice must not double-count.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 2, keep = "tail", max_expand_lines = 3, retain_lines = 2 })
  append_n(view, 5)
  view:finish()
  -- total 5, ring shows 2 (tail), retained 2 => hidden should be 3, not 5.
  local notice = nil
  for _, line in ipairs(buf.lines) do
    if type(line) == "table" and type(line[1]) == "table" and tostring(line[1][1]):find("lines%)") then
      notice = line[1][1]
    end
  end
  eq(notice, "... (3 lines) (click to expand)", "no double-count hidden")
end

-- Shrink after expand-cap overflow must not double-count hidden lines.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 2, keep = "tail", max_expand_lines = 5, retain_lines = 2 })
  append_n(view, 6)
  view:finish()
  local notice = nil
  for _, line in ipairs(buf.lines) do
    if type(line) == "table" and type(line[1]) == "table" and tostring(line[1][1]):find("lines%)") then
      notice = line[1][1]
    end
  end
  eq(notice, "... (4 lines) (click to expand)", "shrink+overflow no double-count")
end

-- A single hidden line that was dropped from the expand buffer must not index nil,
-- and a ring that outgrew the expand buffer (max_expand_lines < max) must not
-- show a phantom notice: every line is visible, so hidden is 0, matching
-- visible_count.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 10, keep = "head", max_expand_lines = 2, retain_lines = 2 })
  append_n(view, 3)
  view:finish()
  -- ring_count=3 > #all_lines=2 (expand buffer capped); all_skipped=1, so the
  -- clamped-then-summed formula showed "(1 line)" while all 3 lines rendered.
  local notice = nil
  for _, line in ipairs(buf.lines) do
    if type(line) == "table" and type(line[1]) == "table" and tostring(line[1][1]):find("click to expand") then
      notice = line[1][1]
    end
  end
  eq(notice, nil, "no phantom notice when the ring outgrew the expand buffer")
  eq(view:visible_count(), 3, "visible_count agrees: all 3 lines shown")
end

-- Tail keep with an uncapped ring: finish shrinks all_lines but the collapsed
-- rows must re-render, or the buf keeps the pre-shrink lines with no notice
-- while visible_count already reports the retained count.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = math.huge, keep = "tail", retain_lines = 10 })
  append_n(view, 50)
  view:finish()
  eq(view:visible_count(), 10, "tail/huge: visible_count is the retained ring")
  eq(#buf.lines, 11, "tail/huge: buf re-renders with the collapsed notice")
  eq(buf.lines[1][1][1], "... (40 lines) (click to expand)", "tail/huge: notice counts the shrink")
  eq(buf.lines[2], "line41", "tail/huge: oldest retained line follows the notice")
end

-- update_line with a non-positive index must not write outside all_lines.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, keep = "tail", retain_lines = 10 })
  append_n(view, 3)
  view:update_line(0, "zero")
  view:update_line(-1, "neg")
  eq(view.all_lines[0], nil, "update_line(0) is a no-op")
  eq(view.all_lines[-1], nil, "update_line(-1) is a no-op")
  eq(#view.all_lines, 3, "update_line non-positive keeps length")
end


-- Non-finite/fractional opts (r172): NaN max crashed the ring index, NaN
-- retain wiped retained lines, NaN max_line_bytes mangled lines to "…".
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 0 / 0, retain_lines = 0 / 0, max_expand_lines = 0 / 0, max_line_bytes = 0 / 0 })
  append_n(view, 5)
  view:finish()
  eq(view.max, 80, "NaN max_lines falls back to 80")
  eq(view.retain_lines, 200, "NaN retain_lines falls back to 200")
  eq(view.max_expand_lines, 2000, "NaN max_expand_lines falls back to 2000")
  eq(view.max_line_bytes, nil, "NaN max_line_bytes falls back to uncapped")
  eq(#view.all_lines, 5, "NaN retain keeps lines (no wipe)")
  eq(buf.lines[1], "line1", "NaN byte cap leaves lines intact")
end

-- String max_lines must coerce instead of erroring or defaulting.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = "3", retain_lines = 10 })
  append_n(view, 5)
  eq(view.max, 3, "string max_lines coerces to a number")
  eq(view.ring_count <= 3, true, "string max_lines caps the ring")
end

-- Non-finite/-inf max_lines fall back to the default instead of uncapping.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = -math.huge, retain_lines = 10 })
  append_n(view, 5)
  eq(view.max, 80, "-inf max_lines falls back to 80")
end

-- Fractional retain must floor, not keep a fractional count (7.5 shown).
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, retain_lines = 2.5 })
  append_n(view, 10)
  view:finish()
  eq(view.retain_lines, 2, "fractional retain floors")
  eq(#view.all_lines, 2, "fractional retain keeps floored count")
  eq(view.all_skipped, 8, "fractional retain counts drops exactly")
end

-- Negative retain/max_expand clamp to 0 instead of inflating counts.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, retain_lines = -5, max_expand_lines = -1 })
  append_n(view, 4)
  view:finish()
  eq(view.retain_lines, 0, "negative retain clamps to 0")
  eq(view.max_expand_lines, 0, "negative max_expand clamps to 0")
  eq(view.all_skipped, 4, "negative caps count drops without inflation")
end

-- inf max_lines stays the deliberate uncapped view (edit diffs pass it).
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = math.huge, keep = "head" })
  append_n(view, 3)
  eq(view.max, math.huge, "inf max_lines stays uncapped")
  eq(#buf.lines, 3, "inf max_lines shows all lines")
end

-- update_line with NaN/string/fractional index must not raise.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, retain_lines = 10 })
  append_n(view, 3)
  local ok_nan = pcall(function() view:update_line(0 / 0, "nan") end)
  ok(ok_nan, "update_line(NaN) is a no-op, not a raise")
  local ok_str = pcall(function() view:update_line("1", "str") end)
  ok(ok_str, "update_line(string) is a no-op, not a raise")
  eq(view.all_lines[1], "line1", "bad update_line wrote nothing")
  view:update_line(1.5, "frac")
  eq(view.all_lines[1], "frac", "fractional update_line floors to a whole line")
end

-- The expand cap drops lines from all_lines while the ring keeps showing them.
-- A ring slot reused by a dropped line must lose its old index, or a late
-- update_line (the async highlight task) paints the wrong visible row.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 4, keep = "tail", max_expand_lines = 4 })
  append_n(view, 7)
  eq(#view.all_lines, 4, "expand cap holds its lines")
  eq(view.all_skipped, 3, "later lines are counted as skipped")
  eq(view.ring[1], "line5", "ring shows the lines past the cap")
  eq(view.ring[4], "line4", "the one in-cap line stays in the ring")
  local bad = 0
  for i = 1, view.ring_count do
    local m = view.ring_map[i]
    -- Dropped lines must be unmapped; mapped slots must agree with all_lines.
    if (i < 4 and m ~= nil) or (m ~= nil and view.all_lines[m] ~= view.ring[i]) then
      bad = bad + 1
    end
  end
  eq(bad, 0, "no stale index for a dropped line")
  view:update_line(1, "updated")
  eq(view.all_lines[1], "updated", "update_line still writes all_lines")
  eq(view.ring[1], "line5", "update_line leaves the visible row alone")
end

-- A ring slot that still holds an in-cap line keeps its index, so a late
-- highlight reaches the row the user sees.
do
  local buf = mock_buf()
  local view = ToolView.new(buf, { max_lines = 3, keep = "tail", max_expand_lines = 10 })
  append_n(view, 5)
  local mapped = 0
  for i = 1, view.ring_count do
    if view.ring_map[i] then mapped = mapped + 1 end
  end
  eq(mapped, 3, "in-cap lines stay mapped")
  view:update_line(5, "updated")
  eq(view.all_lines[5], "updated", "all_lines takes the update")
  eq(view.ring[2], "updated", "the matching ring row is the one repainted")
  eq(view.ring[3], "line3", "other rows are untouched")
end

print(string.format("tool_view: %d passed, %d failed", T.pass, T.fail))
if T.fail > 0 then os.exit(1) end
