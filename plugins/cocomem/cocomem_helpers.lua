local M = {}

function M.message_text(msg)
  if type(msg) ~= "table" then
    return ""
  end
  local parts = {}
  local content = msg.content
  if type(content) == "string" then
    parts[#parts + 1] = content
  elseif type(content) == "table" then
    for _, b in ipairs(content) do
      if type(b) == "table" and b.type == "text" and type(b.text) == "string" then
        parts[#parts + 1] = b.text
      elseif type(b) == "string" then
        parts[#parts + 1] = b
      end
    end
  end
  if type(msg.text) == "string" then
    parts[#parts + 1] = msg.text
  end
  return table.concat(parts, " ")
end

function M.matches(text, query)
  if query == nil or query == "" then
    return true
  end
  text = string.lower(text or "")
  for word in string.gmatch(string.lower(query), "%S+") do
    if not string.find(text, word, 1, true) then
      return false
    end
  end
  return true
end

function M.snippet(text, query, max)
  max = max or 120
  text = text or ""
  if #text <= max then
    return text
  end
  return text:sub(1, max) .. "..."
end

function M.format_sessions(sessions)
  local lines = {}
  for _, s in ipairs(sessions) do
    lines[#lines + 1] = (s.id or "") .. " " .. (s.title or "")
  end
  return table.concat(lines, "\n")
end

function M.format_brief(sessions)
  local lines = { "Recent sessions:" }
  for i, s in ipairs(sessions) do
    if i > 8 then
      break
    end
    lines[#lines + 1] = "- " .. (s.id or "") .. " " .. (s.title or "")
  end
  return table.concat(lines, "\n")
end

return M
