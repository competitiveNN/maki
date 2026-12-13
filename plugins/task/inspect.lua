-- task_inspect reports what a moved subagent is doing, so a parent can tell
-- "still working" from "stuck" before it waits or stops it.

local DESCRIPTION = [[Inspect a background subagent by id: its activity (working, waiting or idle), how long since its last transcript message, and the tool calls still unanswered. Use it after a task moved to the background (timeout, Ctrl+B or background = true) to decide whether to keep waiting (task_wait), message it (task_message, with interrupt to cut a stuck step) or stop it (task_stop). A large idle time with a pending shell command usually means it is stuck on that command.]]
local ID_DESCRIPTION = "Task id from its receipt"
local MAX_INPUT_CHARS = 200

local function header_buf(name)
  local buf = maki.ui.buf()
  buf:line({ { name } })
  return buf
end

local function short_input(input)
  if type(input) ~= "table" then
    return tostring(input)
  end
  -- encode returns (nil, err) on failure (recursive/too-deep tables): #
  -- of nil would raise and lose the whole inspection.
  local ok, text = pcall(function()
    return maki.json.encode(input)
  end)
  if not ok or type(text) ~= "string" then
    return tostring(input)
  end
  if #text > MAX_INPUT_CHARS then
    text = text:sub(1, MAX_INPUT_CHARS) .. "…"
  end
  return text
end

local function reply(info)
  local lines = {
    ("%s (%s) is %s"):format(info.name, info.id, info.activity),
    ("Running for %ss"):format(info.running_secs),
  }
  if info.idle_secs then
    lines[#lines + 1] = ("No new message for %ss"):format(info.idle_secs)
  end
  if #info.waiting_on > 0 then
    lines[#lines + 1] = "Waiting on: " .. table.concat(info.waiting_on, ", ")
  end
  if #info.pending > 0 then
    lines[#lines + 1] = "Pending tool calls:"
    for _, call in ipairs(info.pending) do
      lines[#lines + 1] = ("- %s (%s): %s"):format(call.name, call.id, short_input(call.input))
    end
    if info.pending_truncated then
      lines[#lines + 1] = "(older pending calls omitted)"
    end
  end
  return {
    llm_output = table.concat(lines, "\n"),
    header = header_buf(info.name),
    state = { name = info.name },
  }
end

maki.api.register_tool({
  name = "task_inspect",
  description = DESCRIPTION,
  kind = "execute",
  audiences = { "main" },
  needs_background = true,
  schema = {
    type = "object",
    required = { "id" },
    additionalProperties = false,
    properties = {
      id = { type = "string", description = ID_DESCRIPTION },
    },
  },
  header = function(input)
    return input.id
  end,
  -- A restore hook that returns nothing would also drop the restored header.
  restore = function(_, _, _, ctx)
    local state = ctx:state()
    return state and state.name and { header = header_buf(state.name) } or {}
  end,
  handler = function(input, ctx)
    local info, err = maki.task.inspect(ctx, input.id)
    if not info then
      return { llm_output = err, is_error = true }
    end
    return reply(info)
  end,
})
