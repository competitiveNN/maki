--!strict
-- The shared truncate/expand body that tool plugins render through.
--
-- Click handlers get `ev.row`, a 1-based line in this buf; 0 means the
-- click landed outside it (the header). The handler lives on the buf
-- itself, so any wrapper of the same buf (a batch child's foreign handle)
-- reaches the same toggle. Expansion is never stored: the UI records
-- clicked rows and replays them through `restore` in order, so `toggle`
-- stays a pure flag flip + re-render, deterministic across replays.
-- Async highlighting goes through `maki.async.run`; during restore the
-- runtime runs those tasks inline before snapshotting.
local ToolView = {}
ToolView.__index = ToolView

-- A span is plain text or `{ text, style }`, a line is plain text or a list of spans.
export type Span = string | { string }
export type Line = string | { Span }
export type Opts = {
  max_lines: number?,
  keep: ("head" | "tail")?,
  max_expand_lines: number?,
  retain_lines: number?,
  max_line_bytes: number?,
  width: number?,
}
type Buf = {
  set_lines: (self: Buf, lines: { Line }, opts: { head: number }?) -> (),
  on: (self: Buf, event: string, handler: () -> ()) -> (),
}
type Fields = {
  buf: Buf,
  max: number,
  keep: "head" | "tail",
  max_expand_lines: number,
  retain_lines: number,
  max_line_bytes: number?,
  header: { Line },
  ring: { Line },
  ring_start: number,
  ring_count: number,
  skipped: number,
  all_lines: { Line },
  all_skipped: number,
  expanded: boolean,
  ring_map: { [number]: number },
}
export type ToolView = setmetatable<Fields, typeof(ToolView)>

-- Worst case is a batch child: tool body + batch body indents (2 + 2),
-- plus the transcript's scrollbar column.
local BODY_CHROME_COLS = 5
local MIN_MD_WIDTH = 20
local SEPARATOR: Line = { { "──────", "dim" } }

local function format_line_nr(fmt: string, idx: number): Span
  return { string.format(fmt, idx), "line_nr" }
end

-- Right aligned, so the content column stays put when a number gains a digit.
-- Formats the number alone, callers add their own separator.
function ToolView.line_nr_fmt(max_line_nr: number): string
  return "%" .. #tostring(max_line_nr) .. "d"
end

-- A hand-edited or computed opt can be NaN/inf (truthy in Lua, so `(opts.x)
-- or default` keeps it). NaN as max crashed the ring index, as retain_lines
-- it wiped retained lines, and as max_line_bytes it mangled every line, so
-- non-finite opts fall back to the default (nil for the byte cap).
local function finite_opt(value: number?, fallback: number?): number?
  if type(value) ~= "number" or value ~= value or value == math.huge or value == -math.huge then
    return fallback
  end
  return value
end

-- Truncate a UTF-8 string at a byte boundary that is also a codepoint
-- boundary, appending an ellipsis if truncation happened.
local function utf8_truncate_bytes(s: string, max_bytes: number): string
  if #s <= max_bytes then
    return s
  end
  if max_bytes <= 0 then
    return ""
  end
  local i = max_bytes
  while i > 0 do
    local next_b = s:byte(i + 1)
    if not next_b or next_b < 0x80 or next_b >= 0xC0 then
      break
    end
    i = i - 1
  end
  if i <= 0 then
    return "…"
  end
  return s:sub(1, i) .. "…"
end

local function line_text_bytes(line: Line): number
  if type(line) == "string" then
    return #line
  end
  local n = 0
  for _, span in ipairs(line) do
    if type(span) == "string" then
      n = n + #span
    else
      n = n + #(span[1] or "")
    end
  end
  return n
end

local function truncate_line(line: Line, max_bytes: number?): Line
  if not max_bytes or max_bytes <= 0 then
    return line
  end
  if type(line) == "string" then
    return utf8_truncate_bytes(line, max_bytes)
  end
  if line_text_bytes(line) <= max_bytes then
    return line
  end
  local out: { Span } = {}
  local used = 0
  for _, span in ipairs(line) do
    if used >= max_bytes then
      break
    end
    local text: string, style: string?
    if type(span) == "string" then
      text = span
    else
      text = span[1] or ""
      style = span[2]
    end
    local remaining = max_bytes - used
    if #text > remaining then
      text = utf8_truncate_bytes(text, remaining)
    end
    if style then
      out[#out + 1] = { text, style }
    else
      out[#out + 1] = text
    end
    used = used + #text
  end
  return out
end

-- opts: max_lines (default 80) shown while collapsed, keep "head"|"tail"
-- (default "tail"), max_expand_lines (default 2000) kept for expansion,
-- retain_lines (default 200) kept after finish, max_line_bytes (optional)
-- per-line byte cap. Lines are stored already cut, so a run of huge lines
-- costs no more than short ones while kept for expansion.
-- With max_lines 0 only the set_header lines show until a click expands the
-- view. The UI puts the line count in the tool header, so the row still says
-- how much is hidden.
function ToolView.new(buf: Buf, opts: Opts?): ToolView
  -- math.huge max_lines is a deliberate uncapped view (edit diffs): keep it.
  local max_lines = opts and opts.max_lines
  if type(max_lines) == "string" then
    max_lines = tonumber(max_lines)
  end
  if type(max_lines) ~= "number" or max_lines ~= max_lines or max_lines == -math.huge then
    max_lines = nil
  end
  return setmetatable({
    buf = buf,
    max = math.max(math.floor(max_lines or 80), 0),
    keep = (opts and opts.keep) or "tail",
    max_expand_lines = math.max(math.floor(finite_opt(opts and opts.max_expand_lines, 2000) :: number), 0),
    retain_lines = math.max(math.floor(finite_opt(opts and opts.retain_lines, 200) :: number), 0),
    max_line_bytes = finite_opt(opts and opts.max_line_bytes) and math.floor(finite_opt(opts and opts.max_line_bytes) :: number) or nil,
    header = {},
    ring = {},
    ring_start = 1,
    ring_count = 0,
    skipped = 0,
    all_lines = {},
    all_skipped = 0,
    expanded = false,
    ring_map = {},
  }, ToolView)
end

function ToolView.set_header(self: ToolView, lines: { Line })
  self.header = lines
  self:flush()
end

function ToolView.clear(self: ToolView)
  self.ring = {}
  self.ring_start = 1
  self.ring_count = 0
  self.skipped = 0
  self.all_lines = {}
  self.all_skipped = 0
  self.ring_map = {}
  self:flush()
end

-- Ring bookkeeping shared by append and the finish-time shrink. All_idx is
-- the line's index in all_lines, nil once the expansion cap drops it. The map
-- is assigned unconditionally: a slot reused by a dropped line must lose its
-- old index, or update_line writes the highlight into the wrong visible row.
-- Returns false when the caller should skip its flush (head keep, collapsed).
function ToolView.ring_append(self: ToolView, line: Line, all_idx: number?): boolean
  if self.ring_count < self.max then
    self.ring_count = self.ring_count + 1
    self.ring[self.ring_count] = line
    self.ring_map[self.ring_count] = all_idx
    return true
  elseif self.keep == "head" or self.max == 0 then
    self.skipped = self.skipped + 1
    return self.expanded
  end
  self.ring[self.ring_start] = line
  self.ring_map[self.ring_start] = all_idx
  self.ring_start = (self.ring_start % self.max) + 1
  self.skipped = self.skipped + 1
  return true
end

function ToolView.append(self: ToolView, line: Line)
  line = truncate_line(line, self.max_line_bytes)
  local all_idx
  if #self.all_lines < self.max_expand_lines then
    self.all_lines[#self.all_lines + 1] = line
    all_idx = #self.all_lines
  else
    self.all_skipped = self.all_skipped + 1
  end
  if not self:ring_append(line, all_idx) then
    return
  end
  self:flush()
end

function ToolView.append_text(self: ToolView, text: string)
  for _, line in ipairs(maki.split(text, "\n")) do
    self:append(line)
  end
end

-- Append {content} with line numbers, then syntax-highlight it for {ext}
-- asynchronously. Returns false when {content} is empty.
function ToolView.set_highlight(self: ToolView, content: string, ext: string?): boolean
  local lang = ext or "md"
  if content:sub(-1) == "\n" then
    content = content:sub(1, -2)
  end
  if content == "" then
    return false
  end
  local lines = maki.split(content, "\n")

  local fmt = ToolView.line_nr_fmt(#lines) .. " "
  for idx, line in ipairs(lines) do
    self:append({ format_line_nr(fmt, idx), { line } })
  end

  maki.async.run(function()
    local highlighted = maki.ui.highlight(content, lang)
    if not highlighted then
      return
    end
    for idx, hl_line in ipairs(highlighted :: { { Span } }) do
      if not self.all_lines[idx] then
        break
      end
      local spans: { Span } = { format_line_nr(fmt, idx) }
      for _, seg in ipairs(hl_line) do
        spans[#spans + 1] = seg
      end
      self:update_line(idx, spans)
    end
    self:flush()
  end)

  return true
end

-- Content rows on screen, for callers with their own per-row click targets. A
-- single hidden line is drawn as itself instead of a notice, so it counts as
-- content too. Rows line up with `all_lines` under keep = "head"; keep = "tail"
-- prints its notice first and shifts them.
function ToolView.visible_count(self: ToolView): number
  if self.expanded then
    return #self.all_lines
  end
  -- Total lines not shown = dropped from the expand buffer plus the retained
  -- lines outside the visible ring. `skipped` alone is stale after the
  -- finish-time shrink (it is rebuilt for the retained window), so derive
  -- the inline-single case from the retained counts instead.
  local hidden = self.all_skipped + (#self.all_lines - self.ring_count)
  if hidden < 0 then
    hidden = 0
  end
  return self.ring_count + (self.max > 0 and hidden == 1 and 1 or 0)
end

function ToolView.toggle(self: ToolView)
  self.expanded = not self.expanded
  self:flush()
end

function ToolView.flush(self: ToolView)
  local lines: { Line } = {}

  for _, h in ipairs(self.header) do
    lines[#lines + 1] = truncate_line(h, self.max_line_bytes)
  end
  if #self.header > 0 and (self.expanded or self.max > 0) then
    lines[#lines + 1] = SEPARATOR
  end

  if self.expanded then
    for _, line in ipairs(self.all_lines) do
      lines[#lines + 1] = truncate_line(line, self.max_line_bytes)
    end
    if self.all_skipped > 0 then
      lines[#lines + 1] = { { self.all_skipped .. " lines omitted", "dim" } }
    end
  elseif self.max > 0 then
    -- Collapsed notice: total lines not shown = lines dropped from the
    -- expandable buffer plus retained lines outside the visible ring. Before
    -- shrink this equals `skipped`; after shrink `skipped` was reset when the
    -- ring was rebuilt, so derive it from the retained counts instead. The
    -- same total as visible_count: clamping the ring term before the sum
    -- would double-count when the ring holds lines the expand buffer already
    -- dropped (max_expand_lines < max) -- all_skipped already paid for those.
    local hidden_from_ring = #self.all_lines - self.ring_count
    local hidden = self.all_skipped + hidden_from_ring
    if hidden < 0 then
      hidden = 0
    end
    local notice: Line?
    if hidden >= 2 then
      notice = { { "... (" .. hidden .. " lines) (click to expand)", "dim" } }
    elseif hidden == 1 then
      -- Inline only when the single hidden line is still in the retained
      -- buffer (dropped from the ring window, not from the expand buffer).
      if hidden_from_ring == 1 then
        local hidden_idx = self.ring_count + 1
        if self.keep == "tail" then
          hidden_idx = 1
        end
        notice = self.all_lines[hidden_idx]
      else
        notice = { { "... (1 line) (click to expand)", "dim" } }
      end
    else
      notice = nil
    end

    if self.keep == "tail" and notice then
      lines[#lines + 1] = truncate_line(notice, self.max_line_bytes)
    end

    for i = 0, self.ring_count - 1 do
      -- Modulo only after the ring wrapped: `x % math.huge` is NaN in Luau,
      -- and uncapped views (max_lines = math.huge) never wrap.
      local idx = self.ring_start == 1 and (i + 1) or (((self.ring_start - 1 + i) % self.max) + 1)
      lines[#lines + 1] = truncate_line(self.ring[idx], self.max_line_bytes)
    end

    if self.keep == "head" and notice then
      lines[#lines + 1] = truncate_line(notice, self.max_line_bytes)
    end
  end

  -- The header says what runs, so a row that moved to the background keeps
  -- it. The separator stays out: with the output gone it divides nothing.
  self.buf:set_lines(lines, { head = #self.header })
end

function ToolView.update_line(self: ToolView, all_idx: number, line: Line)
  -- Dropped by the finish-time shrink: the line is gone, don't resurrect it.
  -- A NaN index raises on assignment and a string one compares badly, so
  -- only a finite whole index in range may write.
  if type(all_idx) ~= "number" or all_idx ~= all_idx or all_idx == math.huge or all_idx == -math.huge then
    return
  end
  all_idx = math.floor(all_idx)
  if all_idx < 1 or all_idx > #self.all_lines then
    return
  end
  line = truncate_line(line, self.max_line_bytes)
  self.all_lines[all_idx] = line
  for ri = 1, self.ring_count do
    if self.ring_map[ri] == all_idx then
      self.ring[ri] = line
      return
    end
  end
end

-- After a call finishes, keep only retain_lines of all_lines: a finished
-- call is rarely expanded, and 2000 lines pinned per call add up over a
-- session. Expansion past the shrink point shows what remains. Rebuilds the
-- ring from the retained lines so ring_map has no holes.
function ToolView.shrink(self: ToolView)
  -- An expanded view is what the user asked for: keep all of it.
  if self.expanded then
    return
  end
  local n = #self.all_lines
  if n <= self.retain_lines then
    return
  end
  local start = self.keep == "head" and 1 or (n - self.retain_lines + 1)
  local retained = {}
  for i = 1, self.retain_lines do
    retained[i] = self.all_lines[start + i - 1]
  end
  self.all_lines = retained
  self.all_skipped = self.all_skipped + (n - self.retain_lines)
  self.ring = {}
  self.ring_start = 1
  self.ring_count = 0
  self.skipped = 0
  self.ring_map = {}
  for idx, line in ipairs(retained) do
    self:ring_append(line, idx)
  end
end

-- Call once after the last append so the collapsed notice renders.
function ToolView.finish(self: ToolView)
  local before_skipped = self.all_skipped
  self:shrink()
  -- Flush when the collapsed render is stale: head/max0 views never flushed
  -- trailing appends, and a shrink changes the totals for every keep mode
  -- (tail with an uncapped ring kept showing all pre-shrink lines).
  if ((self.keep == "head" or self.max == 0)
    and (self.skipped > 0 or self.all_skipped > 0))
    or (self.all_skipped > before_skipped and not self.expanded) then
    self:flush()
  end
end

function ToolView.restore_lines(lines: { Line }, opts: Opts?): Buf
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, opts)
  for _, line in ipairs(lines) do
    view:append(line)
  end
  view:finish()
  buf:on("click", function()
    view:toggle()
  end)
  return buf
end

-- Rebuild a collapsed view from a tool's saved llm_output, click-to-toggle
-- wired. For `restore` hooks.
function ToolView.restore(output: string, opts: Opts?): Buf
  return ToolView.restore_lines(maki.split(output, "\n"), opts)
end

-- Same, for tools whose live output goes through markdown (`format =
-- "markdown"`). {opts.width} is the wrap width and defaults to the body
-- column of the current terminal. Errors stay plain, as they do live.
function ToolView.restore_markdown(output: string, is_error: boolean?, opts: Opts): Buf
  if not is_error then
    local width = opts.width or math.max(maki.ui.terminal_size().cols - BODY_CHROME_COLS, MIN_MD_WIDTH)
    local ok, md_lines = pcall(maki.ui.markdown, output, width)
    if ok then
      return ToolView.restore_lines(md_lines, opts)
    end
  end
  return ToolView.restore(output, opts)
end

return ToolView
