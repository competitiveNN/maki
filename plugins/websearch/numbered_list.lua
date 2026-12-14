local NO_RESULTS_MSG = require("constants").NO_RESULTS_MSG

-- Decoded results -> model-facing text with no markup: a numbered title (and
-- date, when the backend sends one), then the url and the snippet, which
-- SearXNG calls content. Entries without a url are skipped.
local function numbered_list(items, max_results)
  if type(items) ~= "table" then items = {} end
  local max = max_results
  if type(max) == "string" then
    max = tonumber(max)
  end
  if type(max) ~= "number" or max ~= max then
    max = math.huge
  end
  max = math.floor(max)
  -- A negative cap is not "unlimited": it selects nothing.
  if max < 0 then
    max = 0
  end
  local lines, n = {}, 0
  -- Numeric keys in order, not ipairs: a luanil null element leaves a hole
  -- that ipairs (and #) stop at, dropping every later result.
  local indices = {}
  for k in pairs(items) do
    if type(k) == "number" and k >= 1 and k == math.floor(k) and k < math.huge then
      indices[#indices + 1] = k
    end
  end
  table.sort(indices)
  for _, idx in ipairs(indices) do
    local item = items[idx]
    if n >= max then break end
    if type(item) == "table" and type(item.url) == "string" and item.url ~= "" then
      n = n + 1
      local title = type(item.title) == "string" and item.title or item.url
      if type(item.published) == "string" then
        title = title .. " (" .. item.published .. ")"
      end
      local snippet = type(item.snippet) == "string" and item.snippet
        or type(item.content) == "string" and item.content
        or ""
      lines[n] = string.format("%d. %s\n   %s\n   %s", n, title, item.url, snippet)
    end
  end
  if n == 0 then
    return NO_RESULTS_MSG
  end
  return table.concat(lines, "\n")
end

return numbered_list
