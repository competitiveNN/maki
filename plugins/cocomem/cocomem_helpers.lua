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

function M.role_of(msg)
  if type(msg) ~= "table" then return "?" end
  return tostring(msg.role or msg.type or "?")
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

function M.fts_query(query)
  local terms = {}
  for word in string.gmatch(string.lower(tostring(query or "")), "%S+") do
    local w = word:gsub("[^%w_]", "")
    if #w > 0 then terms[#terms + 1] = w .. "*" end
  end
  if #terms == 0 then return nil end
  return table.concat(terms, " AND ")
end

function M.format_sessions(rows)
  local lines = {}
  for _, s in ipairs(rows or {}) do
    local id = s.id or s[1] or ""
    local title = s.title or s[2] or ""
    local n = s.message_count or s[3]
    if n ~= nil then
      lines[#lines + 1] = tostring(id) .. "  [" .. tostring(n) .. " msgs]  " .. tostring(title)
    else
      lines[#lines + 1] = tostring(id) .. " " .. tostring(title)
    end
  end
  if #lines == 0 then return "no sessions indexed (run /cocomem index)" end
  return table.concat(lines, "\n")
end

function M.format_brief(rows)
  local lines = { "Recent sessions:" }
  local n = 0
  for _, s in ipairs(rows or {}) do
    n = n + 1
    if n > 10 then break end
    local id = s.id or s[1] or ""
    local title = s.title or s[2] or ""
    local c = s.message_count or s[3]
    if c ~= nil then
      lines[#lines + 1] = "- " .. tostring(id) .. " [" .. tostring(c) .. "] " .. tostring(title)
    else
      lines[#lines + 1] = "- " .. tostring(id) .. " " .. tostring(title)
    end
  end
  if n == 0 then lines[#lines + 1] = "- no sessions indexed (run /cocomem index)" end
  return table.concat(lines, "\n")
end

function M.format_hits(rows, query)
  local lines = {}
  for _, r in ipairs(rows or {}) do
    local sid = tostring(r.session_id or r[1] or "")
    local idx = tostring(r.idx or r[2] or "?")
    local role = tostring(r.role or r[3] or "?")
    local text = r.snippet or r.text or r[4] or r[5] or ""
    lines[#lines + 1] = sid .. ":" .. idx .. " [" .. role .. "] " .. M.snippet(tostring(text), query, 160)
  end
  if #lines == 0 then return "no matches" end
  return table.concat(lines, "\n")
end

function M.format_read(rows, session_id, around)
  local lines = { "session " .. tostring(session_id) .. " (around " .. tostring(around) .. "):" }
  for _, r in ipairs(rows or {}) do
    local idx = tostring(r.idx or r[1] or "?")
    local role = tostring(r.role or r[2] or "?")
    local text = tostring(r.text or r[3] or "")
    lines[#lines + 1] = idx .. " [" .. role .. "]: " .. text
  end
  if #(rows or {}) == 0 then lines[#lines + 1] = "(no messages)" end
  return table.concat(lines, "\n")
end

return M
