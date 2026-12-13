local M = {}
local numbered_list = require("numbered_list")
local NOT_AN_OBJECT_MSG = require("constants").NOT_AN_OBJECT_MSG

M.ENDPOINT = "https://kagi.com/api/v1/search"

local BODY_PREVIEW_BYTES = 200
local MAX_CODEPOINT = 0x10FFFF
-- Null fields read as absent, so `data = null` on an error is a missing table.
local DECODE_OPTS = { luanil = { object = true, array = true } }
-- The categories Kagi's own markdown renders, in its order; related searches,
-- interesting finds and creator listings are dropped.
local CATEGORIES = { "search", "news", "video", "podcast", "image" }
-- Kagi wraps query-term matches in titles and snippets with these tags.
local HIGHLIGHT_TAGS = { "</?strong>", '<span class="ln%-search%-highlight">', "</span>" }
local NAMED_ENTITIES = { amp = "&", lt = "<", gt = ">", quot = '"', apos = "'", nbsp = " " }

-- Codepoint -> UTF-8 bytes. The host sandbox is Luau (which has utf8), but
-- the plugin test suites run under LuaJIT 5.1, which has no utf8 stdlib, so
-- encoding by hand keeps the module usable in both. The surrounding pattern
-- guard rejects out-of-range codes.
local function utf8_encode(cp)
  if cp < 0x80 then
    return string.char(cp)
  elseif cp < 0x800 then
    return string.char(0xC0 + math.floor(cp / 0x40), 0x80 + cp % 0x40)
  elseif cp < 0x10000 then
    return string.char(0xE0 + math.floor(cp / 0x1000), 0x80 + math.floor(cp / 0x40) % 0x40, 0x80 + cp % 0x40)
  else
    return string.char(0xF0 + math.floor(cp / 0x40000), 0x80 + math.floor(cp / 0x1000) % 0x40,
      0x80 + math.floor(cp / 0x40) % 0x40, 0x80 + cp % 0x40)
  end
end

-- An entity it does not know returns nil, which leaves the text as it was.
local function decode_entity(entity)
  local hex = entity:match("^#[xX](%x+)$")
  local digits = hex or entity:match("^#(%d+)$")
  if not digits then
    return NAMED_ENTITIES[entity]
  end
  local code = tonumber(digits, hex and 16 or 10)
  if not code or code < 0 or code > MAX_CODEPOINT then return nil end
  -- Surrogates (U+D800-U+DFFF) and NUL have no valid UTF-8 scalar; encoding
  -- them yields bytes the host String constructor rejects, aborting the
  -- whole result list. Leave such entities untouched like unknown ones.
  if code == 0 or (code >= 0xD800 and code <= 0xDFFF) then return nil end
  return utf8_encode(code)
end

local function clean(text)
  if type(text) ~= "string" then
    return nil
  end
  for _, tag in ipairs(HIGHLIGHT_TAGS) do
    text = text:gsub(tag, "")
  end
  return (text:gsub("&(#?%w+);", decode_entity))
end

-- Numeric keys in order: a luanil null element leaves a hole ipairs stops at.
local function ordered_items(t)
  local indices = {}
  for k in pairs(t) do
    if type(k) == "number" and k >= 1 and k == math.floor(k) and k < math.huge then
      indices[#indices + 1] = k
    end
  end
  table.sort(indices)
  local out = {}
  for _, idx in ipairs(indices) do
    out[#out + 1] = t[idx]
  end
  return out
end

function M.request_body(query, num_results)
  return maki.json.encode({ query = query, limit = num_results })
end

-- Error envelope -> its messages and trace id, or nil when the body is not
-- one. The spec names the array `error`, the server sends `errors`.
function M.error_text(body)
  if type(body) ~= "string" then return nil end
  local parsed = maki.json.decode(body, DECODE_OPTS)
  local errors = type(parsed) == "table" and (parsed.errors or parsed.error)
  if type(errors) == "string" or type(errors) == "number" then
    local trace = type(parsed.meta) == "table" and parsed.meta.trace
    return tostring(errors) .. (type(trace) == "string" and (" (trace id: " .. trace .. ")") or "")
  end
  if type(errors) ~= "table" then
    return nil
  end
  local messages = {}
  for _, detail in ipairs(ordered_items(errors)) do
    local message = type(detail) == "table" and (detail.message or detail.code) or detail
    if type(message) == "number" then
      message = tostring(message)
    end
    if type(message) == "string" and message ~= "" then
      table.insert(messages, message)
    end
  end
  if #messages == 0 then
    return nil
  end
  local trace = type(parsed.meta) == "table" and parsed.meta.trace
  return table.concat(messages, "; ") .. (type(trace) == "string" and (" (trace id: " .. trace .. ")") or "")
end

-- /search body -> model-facing text. `limit` caps each category on its own,
-- and every result Kagi sent is kept.
function M.format_results(body)
  body = type(body) == "string" and body or ""
  local parsed, decode_err = maki.json.decode(body, DECODE_OPTS)
  local preview = body:sub(1, BODY_PREVIEW_BYTES)
  if type(parsed) ~= "table" then
    return nil, "Kagi returned invalid JSON: " .. (decode_err or NOT_AN_OBJECT_MSG) .. " (body: " .. preview .. ")"
  end
  if type(parsed.data) ~= "table" then
    return nil, "Kagi returned no data: " .. (M.error_text(body) or preview)
  end
  local results = {}
  for _, category in ipairs(CATEGORIES) do
    local items = parsed.data[category]
    for _, item in ipairs(type(items) == "table" and ordered_items(items) or {}) do
      if type(item) == "table" then
        table.insert(results, {
          url = item.url,
          title = clean(item.title),
          published = type(item.time) == "string" and item.time:match("^[^T]+") or nil,
          snippet = clean(item.snippet),
        })
      end
    end
  end
  return numbered_list(results, #results)
end

return M
