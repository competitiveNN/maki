local constants = require("constants")
local NO_RESULTS_MSG = constants.NO_RESULTS_MSG
local NOT_AN_OBJECT_MSG = constants.NOT_AN_OBJECT_MSG
local MCP_ERROR_PREFIX = "MCP error: "
local MCP_TOOL_ERROR_PREFIX = "MCP tool error: "
local UNKNOWN_ERROR_MSG = "unknown error"
-- Null fields read as absent, so `parsed.error ~= nil` means a real error.
local DECODE_OPTS = { luanil = { object = true, array = true } }

-- A decoded JSON value is an object only if all its keys are strings (or it
-- is empty); arrays decode to tables with numeric keys and must not be
-- treated as a JSON object.
local function is_object(t)
  if type(t) ~= "table" then return false end
  for k in pairs(t) do
    if type(k) ~= "string" then return false end
  end
  return true
end

local function extract_text(parsed)
  local result = type(parsed.result) == "table" and parsed.result
  local content = result and result.content
  -- First text block in index order: a luanil null at [1] leaves a hole, so
  -- indexing [1] alone lost the block behind it.
  local text
  if type(content) == "table" then
    local indices = {}
    for k in pairs(content) do
      if type(k) == "number" and k >= 1 and k == math.floor(k) and k < math.huge then
        indices[#indices + 1] = k
      end
    end
    table.sort(indices)
    for _, idx in ipairs(indices) do
      local first = content[idx]
      local candidate = type(first) == "table" and first.text
      if type(candidate) == "string" and #candidate > 0 then
        text = candidate
        break
      end
    end
  end
  return text
end

-- Rate limits and auth failures come back as HTTP 200 with a jsonrpc error
-- or result.isError, so without this the tool would answer "no results" and
-- the model would believe the web had nothing to say.
local function failure_message(parsed)
  local err = parsed.error
  if err ~= nil then
    local message
    if type(err) == "table" then
      message = err.message or err.code or err.error
      if message == nil then
        -- luanil hole at [1]: scan numeric keys in order.
        local indices = {}
        for k in pairs(err) do
          if type(k) == "number" and k >= 1 and k == math.floor(k) and k < math.huge then
            indices[#indices + 1] = k
          end
        end
        table.sort(indices)
        for _, idx in ipairs(indices) do
          local v = err[idx]
          if v ~= nil then message = v; break end
        end
      end
    else
      message = err
    end
    if type(message) == "table" then
      message = message.message or message.code or message.error
    end
    if type(message) == "string" or type(message) == "number" or type(message) == "boolean" then
      message = tostring(message)
    else
      message = nil
    end
    return MCP_ERROR_PREFIX .. (message or UNKNOWN_ERROR_MSG)
  end
  if type(parsed.result) == "table" and parsed.result.isError then
    return MCP_TOOL_ERROR_PREFIX .. (extract_text(parsed) or UNKNOWN_ERROR_MSG)
  end
end

local function parse_sse_response(body)
  if type(body) ~= "string" then return NO_RESULTS_MSG end
  -- WHATWG SSE: ignore a leading BOM.
  if body:sub(1, 3) == "\239\187\191" then body = body:sub(4) end
  -- SSE line terminators are LF, CRLF, or a lone CR, so split on both CR and
  -- LF: splitting on LF only merged CR-separated events into one undecodable
  -- "data:" payload.
  for line in body:gmatch("[^\r\n]+") do
    -- SSE allows an optional single space after "data:".
    local data = line:match("^data: ?(.*)$")
    data = data and data:gsub("%s+$", "")
    if data and data ~= "" then
      local parsed, parse_err = maki.json.decode(data, DECODE_OPTS)
      if not is_object(parsed) then
        return nil, "SSE JSON parse error: " .. (parse_err or NOT_AN_OBJECT_MSG)
      end
      local failure = failure_message(parsed)
      if failure then
        return nil, failure
      end
      local text = extract_text(parsed)
      if text then
        return text
      end
    end
  end
  return NO_RESULTS_MSG
end

return parse_sse_response
