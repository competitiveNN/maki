local REQUEST_TIMEOUT_SECS = 25
local DEFAULT_NUM_RESULTS = 8
-- Null fields read as absent: `data.error or data.message` and friends test truthiness.
local DECODE_OPTS = { luanil = { object = true, array = true } }

local parse_sse_response = require("parse_sse")
local providers = require("providers")
local searxng = require("searxng")
local kagi = require("kagi")
local enabled_providers = require("enabled_providers")
local NOT_AN_OBJECT_MSG = require("constants").NOT_AN_OBJECT_MSG
local truncate = require("maki.truncate")
local ToolView = require("maki.tool_view")
local output_limits = require("maki.output_limits")

-- Every backend the table knows, so the option's wording cannot drift from
-- the providers that exist: the fork added five MCP backends and the list
-- still named four.
local function provider_desc()
  local names, envs = {}, {}
  for name, backend in pairs(providers) do
    if type(backend) == "table" then -- skip the lookup helper
      names[#names + 1] = string.format('"%s" (%s)', name, backend.label)
      envs[#envs + 1] = backend.env
    end
  end
  table.sort(names)
  table.sort(envs)
  return 'Search backend: one of '
    .. table.concat(names, ", ")
    .. '. Default "exa". Each backend reads its own key from the environment ('
    .. table.concat(envs, ", ")
    .. '); only "searxng" takes the time_range parameter.'
end

local opts = maki.api.register_options(output_limits.extend({
  provider = {
    default = "exa",
    type = "string",
    desc = provider_desc(),
  },
  enabled_providers = {
    -- Blank means "all of them", which is the only default that leaves the gate
    -- a no-op for a user who picks some other provider.
    default = "",
    type = "string",
    desc = "Comma-separated list of selectable providers (e.g. 'exa,searxng,kagi'); blank allows every provider.",
  },
  searxng_base_url = {
    default = "",
    type = "string",
    desc = "SearXNG instance URL; falls back to the `SEARXNG_BASE_URL` env var. A LAN instance also needs its host in `net.allowed_private_hosts`. Only this backend accepts websearch's `time_range` (day, week, month, or year); its `num_results` is capped by the instance page size.",
  },
  max_response_bytes = {
    default = 5 * 1024 * 1024,
    min = 1024,
    desc = "Stop reading a response after this many bytes, at most 64 MiB.",
  },
}))

-- Provider names are lower-case keys in providers.lua; accept any case or
-- padding the user typed (" EXA ") instead of aborting the load with
-- "unknown provider".
local provider = providers.lookup(opts.provider)
if not provider then
  local names = {}
  for name, p in pairs(providers) do
    if type(p) == "table" then
      table.insert(names, '"' .. name .. '"')
    end
  end
  table.sort(names)
  error(
    'websearch: unknown provider "'
      .. tostring(opts.provider)
      .. '" (expected one of '
      .. table.concat(names, ", ")
      .. ")"
  )
end

-- enabled_providers gates which backends may be picked. It was registered and
-- never read, so a list that omitted the chosen provider changed nothing.
local function check_enabled_names(list)
  for entry in string.gmatch(list, '([^,]+)') do
    local name = entry:match('^%s*(.-)%s*$')
    -- A typo would otherwise surface as "the provider you want is disabled".
    if name ~= '' and type(providers[name:lower()]) ~= "table" then
      error('websearch: plugins.websearch.enabled_providers names an unknown provider "' .. name .. '"')
    end
  end
end

check_enabled_names(opts.enabled_providers)
if not enabled_providers.is_enabled(opts.enabled_providers, opts.provider) then
  error(
    'websearch: provider "'
      .. tostring(opts.provider)
      .. '" is not selectable: plugins.websearch.enabled_providers = "'
      .. tostring(opts.enabled_providers)
      .. '" (leave it blank to allow every provider)'
  )
end

-- An exported but blank variable is still truthy in lua, and a blank key
-- means an empty auth header instead of the keyless path that would work.
local function trim(s)
  return (tostring(s or ""):match("^%s*(.-)%s*$"))
end

local function api_key()
  local key = trim(maki.uv.os_getenv(provider.env))
  return key ~= "" and key or nil
end

local function web_view_opts(ctx)
  local tol = ctx:tool_output_lines()
  return { max_lines = (tol and tol.web) or 3, keep = "head" }
end

-- Coerce a possibly-nil response body to a string so callers can safely
-- :sub/:gmatch/decode it. maki.net.request may return a 2xx response with a
-- nil body (e.g. an empty 204), and nil:sub() / nil:gmatch() would raise
-- inside the search handlers. Declared before fetch: a local declared after
-- its caller resolves to the (nil) global at the call site.
local function coerce_body(resp)
  if resp and resp.body == nil then
    resp.body = ""
  end
  return resp
end

-- Request gate: a failed request or a non-2xx answer becomes an error
-- string, with the server's own reason: what `describe_error` reads out of
-- the body, or failing that a body preview.
local function fetch(url, req_opts, describe_error)
  local resp, err = maki.net.request(url, req_opts)
  if not resp then
    return nil, tostring(err)
  end
  if resp.status < 200 or resp.status >= 300 then
    local body = resp.body or ""
    local reason = (describe_error and describe_error(body)) or body:sub(1, 200)
    return nil, "HTTP " .. tostring(resp.status) .. ": " .. reason
  end
  return coerce_body(resp)
end

local function search_mcp(query, num_results)
  local payload, encode_err = maki.json.encode({
    jsonrpc = "2.0",
    id = 1,
    method = "tools/call",
    params = {
      name = provider.tool,
      arguments = provider.arguments(query, num_results),
    },
  })
  if not payload then
    return nil, "failed to encode request: " .. tostring(encode_err)
  end

  local key = api_key()
  local headers = {
    ["Content-Type"] = "application/json",
    ["Accept"] = "application/json, text/event-stream",
  }
  if key then
    headers[provider.auth_header] = (provider.auth_prefix or "") .. key
  end
  local endpoint = provider.endpoint .. ((not key and provider.keyless_suffix) or "")

  local resp, err = fetch(endpoint, {
    method = "POST",
    body = payload,
    headers = headers,
    timeout = REQUEST_TIMEOUT_SECS,
    max_bytes = opts.max_response_bytes,
  })
  if not resp then
    return nil, err
  end
  local text, sse_err = parse_sse_response(resp.body)
  if text and provider.format then
    text = provider.format(text)
  end
  return text, sse_err
end

local function search_kagi(query, num_results)
  local key = api_key()
  if not key then
    return nil, provider.label .. " search needs " .. provider.env .. " to be set"
  end
  local payload, encode_err = kagi.request_body(query, num_results)
  if not payload then
    return nil, "failed to encode request: " .. tostring(encode_err)
  end
  local resp, err = fetch(kagi.ENDPOINT, {
    method = "POST",
    body = payload,
    headers = {
      ["Content-Type"] = "application/json",
      ["Accept"] = "application/json",
      ["Authorization"] = "Bearer " .. key,
    },
    timeout = REQUEST_TIMEOUT_SECS,
    max_bytes = opts.max_response_bytes,
  }, kagi.error_text)
  if not resp then
    return nil, err
  end
  return kagi.format_results(resp.body)
end

local function search_searxng(query, num_results, time_range)
  local base = searxng.resolve_base(opts.searxng_base_url, maki.uv.os_getenv(provider.env))
  local url, url_err = searxng.search_url(base, query, time_range)
  if not url then
    return nil, url_err
  end
  local resp, err = fetch(url, {
    headers = { ["Accept"] = "application/json" },
    timeout = REQUEST_TIMEOUT_SECS,
    max_bytes = opts.max_response_bytes,
  })
  if not resp then
    return nil, err
  end
  local data, decode_err = maki.json.decode(resp.body, DECODE_OPTS)
  if type(data) ~= "table" then
    -- format=json disabled answers 200 + html; the preview is the clue.
    return nil,
      "SearXNG returned invalid JSON: "
        .. (decode_err or NOT_AN_OBJECT_MSG)
        .. " (body: "
        .. (resp.body or ""):sub(1, 200)
        .. ")"
  end
  return searxng.format_results(data, num_results)
end

local SEARCHERS = { kagi = search_kagi, searxng = search_searxng }
local search = SEARCHERS[provider.transport] or search_mcp

-- time_range only reaches searxng; advertising it to the other backends
-- would spend prompt tokens on a parameter they silently drop.
local properties = {
  query = { type = "string", description = "Search query", required = true },
  num_results = {
    type = "integer",
    description = "Number of results to return (default " .. DEFAULT_NUM_RESULTS .. ")",
  },
}
if provider.transport == "searxng" then
  properties.time_range = {
    type = "string",
    enum = { "day", "week", "month", "year" },
    description = "Only results from the past day, week, month, or year",
  }
end

maki.api.register_tool({
  name = "websearch",
  kind = "fetch",
  description = "Search the web for real-time information using "
    .. provider.label
    .. ".\n\n"
    .. "For time-sensitive queries, use today's date (see Environment).\n\n"
    .. "- Use for current events, documentation, APIs, or anything not in local files.\n"
    .. "- Prefer specific, targeted queries over broad ones.\n"
    .. "- Results include page titles, URLs, and content snippets.",

  schema = {
    type = "object",
    properties = properties,
  },
  permission = "net",
  permission_scopes = "query",
  -- research/general included so subagents keep web search now that the
  -- interpreter only exposes tools the host audience could see itself.
  audiences = { "main", "research_sub", "general_sub", "interpreter" },

  header = function(input)
    return input.query
  end,

  restore = function(_input, output, _is_error, ctx)
    return ToolView.restore(output, web_view_opts(ctx))
  end,

  handler = function(input, ctx)
    local query = input.query
    if not query then
      return { llm_output = "error: query is required", is_error = true }
    end

    -- tonumber coerces "1e999" to inf and passes NaN through (truthy), and
    -- math.floor/max/min propagate NaN: a NaN count reached the backends'
    -- JSON encoding as null/false limits. Coerce non-finite to the default.
    local requested = tonumber(input.num_results)
    if requested == nil or requested ~= requested or requested == math.huge or requested == -math.huge then
      requested = DEFAULT_NUM_RESULTS
    end
    local num_results = math.min(100, math.max(1, math.floor(requested)))

    local text, err = search(query, num_results, input.time_range)
    if not text then
      return { llm_output = "error: " .. tostring(err), is_error = true }
    end

    local max_lines, max_bytes = output_limits.resolve(opts, ctx)
    return {
      llm_output = truncate(text, max_lines, max_bytes),
      body = ToolView.restore(text, web_view_opts(ctx)),
    }
  end,
})
