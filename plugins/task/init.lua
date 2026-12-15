-- This plugin owns the /tasks picker over the subagents spawned here:
-- picker.lua registers the command and the keymap when this file is loaded, so
-- the two cannot be enabled apart and left pointing at each other's absence.

local ToolView = require("maki.tool_view")
local output_limits = require("maki.output_limits")
require("jobs")
require("picker")
require("stop")

local Runner = require("runner")
-- Steering is for parents that chose background delegation, the rest should
-- not pay for the tool's definition.
if Runner.allow_background then
  require("message")
  require("wait")
  require("inspect")
end

local DEFAULT_OUTPUT_LINES = 3
-- A task waiting for a slot has no subagent yet, so this is the one frame the
-- plugin draws on the card itself.
local WAIT_FRAME = { { { "waiting for a free subagent slot", "dim" } } }
local MOVED_RECEIPT = "Subagent %s"
-- The runtime tail names task_stop beside the id tag; the plugin's own line
-- anchors task_message there, where the model first learns the id.
local STEER_NOTE = ". Message it with task_message while it runs"
local FOREGROUND_NOTE = "[Could not start in the background (%s). Ran in the foreground.]"

local description = [[Launch an autonomous subagent to perform tasks independently. Best combined with batch.

Subagent types (set via `subagent_type`):
- `research` (default): Read-only tools. For codebase exploration or gathering context.
- `general`: Full tool access. For delegating implementation work.

Notes:
1. Launch multiple tasks concurrently when possible.
2. The agent's result is not visible to the user. Summarize it in your response.
3. Each invocation starts fresh - inline any needed context into the prompt.
4. Tell it to return concise summaries with file:line refs, not full file contents.
5. A foreground task running past its `timeout` moves itself to the background; the parent keeps working and the result arrives as a message.
]]

local examples = {
  {
    description = "Find auth middleware",
    prompt = "Search the codebase for authentication middleware. Return file paths and a summary of how auth is implemented.",
    model_tier = "weak",
  },
}

-- Standalone runs render markdown on the Rust side (format = "markdown").
-- This mirrors it for restore, batch children and a row that drew a card.
local function result_body(output, is_error, ctx)
  local tol = ctx:tool_output_lines()
  return ToolView.restore_markdown(output, is_error, {
    max_lines = (tol and tol.task) or DEFAULT_OUTPUT_LINES,
    keep = "head",
    max_line_bytes = output_limits.DEFAULT_MAX_LINE_BYTES,
  })
end

local function handler(input, ctx)
  local prepared, prepare_err = Runner.prepare(input, ctx)
  if prepare_err then
    return { llm_output = prepare_err, is_error = true }
  end

  -- Scratch, so the host never picks this empty card as the row's body when it
  -- looks for one on its own.
  local card = maki.ui.buf({ scratch = true })

  -- Opened before the slot wait, so a moved task waiting for a slot can
  -- already take messages: they ride with its first prompt.
  local sess, sess_err = maki.agent.session(ctx, prepared.options)
  if sess_err then
    return { llm_output = prepared.error_context .. sess_err, is_error = true }
  end
  local function receipt()
    local note = Runner.allow_background and STEER_NOTE or ""
    return string.format(MOVED_RECEIPT, prepared.options.name) .. note
  end

  -- pcall so a raised error cannot leak the permit or the session: left to
  -- the garbage collector it keeps the subagent's event relay alive on an
  -- idle VM.
  local foreground_note, permit, timer
  local run_in_background = Runner.allow_background and input.background == true
  local ok, out = pcall(function()
    -- A background task moves before it waits for a slot, so a full house
    -- never holds the model's turn. Once moved it still queues for a slot
    -- like any other task. A blocking task only gets its hook once it holds a
    -- slot. Moving fails where background work is off (a zero
    -- --background-timeout), and then the task simply runs blocking.
    if run_in_background then
      ctx:on_background(receipt)
      local moved, move_err = ctx:background()
      if not moved then
        foreground_note = string.format(FOREGROUND_NOTE, tostring(move_err))
      end
    end

    -- Shown only while every slot is taken, moved subagents included.
    permit = Runner.acquire_slot(function()
      card:set_lines(WAIT_FRAME, { head = #WAIT_FRAME })
      ctx:live_buf(card)
    end)
    card:set_lines({})

    if not run_in_background then
      ctx:on_background(receipt)
    end
    if Runner.live then
      ctx:live_buf(card)
    end

    -- Armed after the slot: the timeout measures run time, not slot wait.
    -- Only a top-level call can move; a spawn (not a scoped run, whose 60 s
    -- deadline would cap a long timeout) is cancelled when the handler returns.
    -- Clamped to a week so a huge timeout still sleeps instead of overflowing.
    -- tonumber passes NaN/inf through (and coerces "1e999" to inf): NaN
    -- failed the > 0 guard silently, inf armed the week clamp. Only a
    -- finite real number counts; anything else present disables the timer,
    -- so the arming test must treat the dropped value as nil, not compare it.
    local timeout_s = tonumber(input.timeout)
    if timeout_s ~= nil and (timeout_s ~= timeout_s or timeout_s == math.huge or timeout_s == -math.huge) then
      timeout_s = nil
    end
    if timeout_s == nil and input.timeout == nil and Runner.allow_background then
      timeout_s = Runner.default_timeout
    end
    if
      not run_in_background
      and Runner.allow_background
      and timeout_s ~= nil
      and timeout_s > 0
      and ctx:tool_use_id() ~= nil
    then
      local sleep_ms = math.floor(math.min(timeout_s, 604800) * 1000)
      local spawned, spawned_task = pcall(maki.async.spawn, function()
        if pcall(maki.async.sleep, sleep_ms) and not ctx:backgrounded() then
          local moved, move_err = ctx:background()
          -- A move that fails leaves the call in the foreground with no
          -- timer left, so say so instead of failing silently.
          if not moved and move_err then
            maki.log.warn("task: move at timeout failed: " .. tostring(move_err))
          end
        end
      end)
      if spawned then
        timer = spawned_task
      else
        maki.log.warn("task: could not arm the timeout timer: " .. tostring(spawned_task))
      end
    end
    return Runner.run(sess, prepared, card)
  end)

  if timer then
    pcall(function()
      timer:cancel()
    end)
  end
  -- Close inside a pcall and release the permit on every path: a close that
  -- raises must not strand the slot for the rest of the session, and a run
  -- error must still surface ahead of a close error.
  local closed, close_err = pcall(function() return sess:close(ok and out or { llm_output = tostring(out), is_error = true }) end)
  local released = true
  local release_err
  if permit then
    released, release_err = pcall(function()
      permit:release()
    end)
  end
  if not ok then
    error(out, 0)
  end
  if not closed then
    error(close_err, 0)
  end
  if not released then
    error(release_err, 0)
  end
  -- A good run hands the row back empty, so it needs a body. A failed one
  -- keeps its card, and the host writes the error under it, so a body would
  -- show that error twice.
  if not out.is_error then
    out.body = result_body(out.llm_output, out.is_error, ctx)
  end
  if foreground_note then
    out.llm_output = foreground_note .. "\n\n" .. out.llm_output
  end
  return out
end

local function header(input)
  return input.description
end

local function restore(_input, output, is_error, ctx)
  return result_body(output, is_error, ctx)
end

maki.api.register_tool({
  name = "task",
  description = description,
  kind = "execute",
  audiences = { "main", "workflow" },
  examples = examples,
  schema = Runner.schema,
  handler = handler,
  header = header,
  restore = restore,
})
