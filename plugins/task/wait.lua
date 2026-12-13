-- task_wait puts the session back in wait mode: it blocks in its turn until
-- a moved call (a batch, say) finishes, and returns that call's final
-- reply, as if the call had never moved.

local DESCRIPTION = [[Wait for a background task by id until it finishes, then return its final result. Use it when you have reviewed what already finished and have nothing else to do but wait for the rest: this call blocks your turn until the task ends, as if it had never moved. Set timeout to give up sooner; the result then still arrives as a message.]]
local ID_DESCRIPTION = "Task id from its receipt"
local TIMEOUT_DESCRIPTION = "Seconds to wait before giving up and letting the result arrive as a message. Omit to wait until the task finishes."
local STILL_RUNNING_REPLY = "Still running after the timeout. Its result arrives as a message; do not wait for it again."

local function header_buf(name)
  local buf = maki.ui.buf()
  buf:line({ { name } })
  return buf
end

-- The waiting task is named on the row so its own wait shows in the task
-- tab. A refused wait keeps the id, like task_stop.
local function reply(waited, id, timed_out)
  if waited.kind == "still_running" then
    return {
      llm_output = STILL_RUNNING_REPLY,
      header = header_buf(waited.name),
      state = { name = waited.name },
    }
  end
  local note = timed_out or ""
  return {
    llm_output = note .. waited.output,
    header = header_buf(waited.name),
    state = { name = waited.name },
  }
end

maki.api.register_tool({
  name = "task_wait",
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
      timeout = { type = "number", description = TIMEOUT_DESCRIPTION },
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
    -- A non-finite timeout must not become an instant give-up (the host
    -- clamps NaN to 0): drop it and wait indefinitely, like an omitted one.
    local timeout = tonumber(input.timeout)
    if timeout ~= nil and (timeout ~= timeout or timeout == math.huge or timeout == -math.huge) then
      timeout = nil
    end
    local waited, err = maki.task.wait(ctx, input.id, timeout and { timeout = timeout } or nil)
    if not waited then
      return { llm_output = err, is_error = true }
    end
    return reply(waited, input.id)
  end,
})
