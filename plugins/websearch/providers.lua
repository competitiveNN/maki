-- The MCP backends answer tools/call with a text content block, so one SSE
-- parser serves them all; what changes is the endpoint, the tool name, the
-- argument names, and how a key rides along. Two backends skip MCP: searxng
-- is a plain GET /search?format=json (searxng.lua), and kagi a POST to its
-- Search API (kagi.lua).

local M = {
  exa = {
    label = "Exa AI",
    endpoint = "https://mcp.exa.ai/mcp",
    env = "EXA_API_KEY",
    auth_header = "x-api-key",
    tool = "web_search_exa",
    arguments = function(query, num_results)
      return {
        query = query,
        numResults = num_results,
        type = "auto",
        livecrawl = "fallback",
      }
    end,
  },
  youcom = {
    label = "You.com",
    endpoint = "https://api.you.com/mcp",
    -- Without a key the plain endpoint answers 401, the free profile serves.
    keyless_suffix = "?profile=free",
    env = "YDC_API_KEY",
    auth_header = "Authorization",
    auth_prefix = "Bearer ",
    tool = "you-search",
    arguments = function(query, num_results)
      return {
        query = query,
        count = num_results,
      }
    end,
  },
  kagi = {
    label = "Kagi",
    transport = "kagi", -- POST /api/v1/search, no free tier
    env = "KAGI_API_KEY",
  },
  -- Self-hosted SearXNG is a plain GET /search?format=json, not an MCP call, so
  -- it rides searxng.lua instead of the shared SSE parser. init.lua documented
  -- "searxng" as a `provider` value and implemented the searcher, but the name
  -- was missing here -- so `provider = "searxng"` aborted the plugin at load
  -- with "unknown provider".
  searxng = {
    label = "SearXNG",
    transport = "searxng",
    env = "SEARXNG_BASE_URL",
  },
  parallel = {
    label = "Parallel",
    endpoint = "https://api.parallel.ai/mcp",
    env = "PARALLEL_API_KEY",
    auth_header = "Authorization",
    auth_prefix = "Bearer ",
    tool = "web-search",
    arguments = function(query, num_results)
      return {
        query = query,
        count = num_results,
      }
    end,
  },
  tinyfish = {
    label = "TinyFish",
    endpoint = "https://mcp.tinyfish.ai/mcp",
    env = "TINYFISH_API_KEY",
    auth_header = "x-api-key",
    tool = "web-search",
    arguments = function(query, num_results)
      return {
        query = query,
        count = num_results,
      }
    end,
  },
  jina = {
    label = "Jina",
    endpoint = "https://mcp.jina.ai/mcp",
    env = "JINA_API_KEY",
    auth_header = "Authorization",
    auth_prefix = "Bearer ",
    tool = "web-search",
    arguments = function(query, num_results)
      return {
        query = query,
        count = num_results,
      }
    end,
  },
  tavily = {
    label = "Tavily",
    endpoint = "https://mcp.tavily.ai/mcp",
    env = "TAVILY_API_KEY",
    auth_header = "Authorization",
    auth_prefix = "Bearer ",
    tool = "web-search",
    arguments = function(query, num_results)
      return {
        query = query,
        count = num_results,
      }
    end,
  },
  firecrawl = {
    label = "Firecrawl",
    endpoint = "https://mcp.firecrawl.dev/mcp",
    env = "FIRECRAWL_API_KEY",
    auth_header = "Authorization",
    auth_prefix = "Bearer ",
    tool = "web-search",
    arguments = function(query, num_results)
      return {
        query = query,
        count = num_results,
      }
    end,
  },
}

-- Resolve a user-typed provider name: trim and lower-case it first, so a
-- padded or upper-case value (" EXA ") selects the same backend instead of
-- aborting the load with "unknown provider".
function M.lookup(name)
  local key = tostring(name or ""):match("^%s*(.-)%s*$"):lower()
  if key == "" then return nil end
  local v = M[key]
  if type(v) ~= "table" then return nil end
  return v
end

return M
