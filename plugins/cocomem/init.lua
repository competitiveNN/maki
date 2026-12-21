local helpers = require("cocomem_helpers")
local Toast = require("maki.toast")

local function notify(msg)
  Toast.show(msg, { title = "cocomem" })
end

local active_win = nil

local function show(text)
  if active_win then
    active_win:close()
    active_win = nil
  end
  local buf = maki.ui.buf({ scratch = true })
  local lines = {}
  for line in string.gmatch((text or "") .. "\n", "([^\n]*)\n") do
    lines[#lines + 1] = line
  end
  if #lines == 0 then
    lines[1] = ""
  end
  buf:set_lines(lines)
  local win = maki.ui.open_win(buf, {
    title = " Cocomem ",
    width = "80%",
    height = "80%",
    border = "rounded",
    focus = true,
    footer = { { "Esc/q", "close" } },
  })
  active_win = win
  while active_win == win do
    local ev = win:recv()
    if not ev or ev.type == "close" then
      break
    elseif ev.type == "key" then
      local k = ev.key
      if k == "<Esc>" or k == "<C-c>" or k == "q" then
        win:close()
        break
      end
    end
  end
  if active_win == win then
    active_win = nil
  end
end

local function session_list()
  local stored, err = maki.session.list()
  if err then
    return nil, tostring(err)
  end
  return stored or {}, nil
end

local function execute(input)
  local cmd = input.command
  if cmd == "sessions" then
    local stored, err = session_list()
    if err then
      return "error: " .. err
    end
    return helpers.format_sessions(stored)
  elseif cmd == "search" then
    local q = input.query or ""
    local stored, err = session_list()
    if err then
      return "error: " .. err
    end
    local results = {}
    for _, s in ipairs(stored) do
      local msgs, merr = maki.session.messages({ session = s.id })
      if not merr and msgs then
        for i, m in ipairs(msgs) do
          local text = helpers.message_text(m)
          if helpers.matches(text, q) then
            results[#results + 1] = (s.id or "") .. ":" .. i .. " " .. helpers.snippet(text, q)
          end
        end
      end
    end
    if #results == 0 then
      return "no matches"
    end
    return table.concat(results, "\n")
  elseif cmd == "read" then
    local msgs, err = maki.session.messages({ session = input.session })
    if err then
      return "error: " .. tostring(err)
    end
    local around = tonumber(input.index) or 1
    local out = {}
    for i = math.max(1, around - 3), math.min(#(msgs or {}), around + 3) do
      out[#out + 1] = i .. ": " .. helpers.message_text(msgs[i])
    end
    if #out == 0 then
      return "no messages"
    end
    return table.concat(out, "\n")
  elseif cmd == "brief" then
    local stored, err = session_list()
    if err then
      return "error: " .. err
    end
    return helpers.format_brief(stored)
  end
  return "unknown command"
end

maki.api.register_tool({
  name = "cocomem",
  description = "Search and read the history of past maki sessions.\n\n"
    .. "- search: find messages matching words.\n"
    .. "- read: show messages.\n"
    .. "- sessions: list recent sessions.\n"
    .. "- brief: summary.",

  schema = {
    type = "object",
    properties = {
      command = {
        type = "string",
        enum = { "search", "read", "sessions", "brief" },
        description = "- `search`: find messages.\n- `read`: show messages.\n- `sessions`: list sessions.\n- `brief`: summary.",
        required = true,
      },
      query = { type = "string", description = "Search words." },
      session = { type = "string", description = "Session id." },
      index = { type = "integer", description = "Message index." },
    },
  },

  header = function(input)
    return input.command or ""
  end,

  handler = function(input, ctx)
    if type(input.tags) == "string" then
      input.tags = { input.tags }
    end
    local out = execute(input or {})
    if type(out) == "string" and out:match("^error:") then
      return { llm_output = out, is_error = true }
    end
    return { llm_output = out }
  end,
})

maki.api.register_command({
  name = "/cocomem",
  description = "Session history: /cocomem [sessions|search <query>|read <id> [index]|brief]",
  nargs = "*",
  handler = function(opts)
    opts = opts or {}
    local args = opts.args or ""
    local parts = {}
    for w in string.gmatch(args, "%S+") do
      parts[#parts + 1] = w
    end
    local sub = parts[1] or "sessions"
    local input = { command = sub }
    if sub == "search" then
      input.query = table.concat(parts, " ", 2)
    elseif sub == "read" then
      input.session = parts[2]
      input.index = tonumber(parts[3])
    elseif sub ~= "sessions" and sub ~= "brief" then
      show("usage: /cocomem [sessions|search <query>|read <id> [index]|brief]")
      return
    end
    local out = execute(input)
    if type(out) == "string" then
      show(out)
      if out:match("^error:") then
        notify(out)
      end
    end
  end,
})
