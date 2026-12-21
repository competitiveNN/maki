local h = require("cocomem_helpers")

local failures = {}

local function case(name, fn)
  local ok, err = pcall(fn)
  if not ok then
    table.insert(failures, name .. ": " .. tostring(err))
  end
end

local function eq(actual, expected, msg)
  if actual ~= expected then
    error((msg or "") .. "\nexpected: " .. tostring(expected) .. "\n  actual: " .. tostring(actual))
  end
end

case("message_text from content blocks", function()
  local msg = { content = { { type = "text", text = "hello" }, { type = "text", text = "world" } } }
  eq(h.message_text(msg), "hello world")
end)

case("message_text from string content", function()
  eq(h.message_text({ content = "hi" }), "hi")
end)

case("matches all words", function()
  eq(h.matches("foo bar baz", "foo baz"), true)
  eq(h.matches("foo bar", "foo qux"), false)
end)

case("matches empty query", function()
  eq(h.matches("anything", ""), true)
  eq(h.matches("anything", nil), true)
end)

case("snippet truncates", function()
  local s = h.snippet("abcdefghijklmnopqrstuvwxyz", "x", 5)
  eq(s, "abcde...")
end)

case("format_sessions", function()
  local out = h.format_sessions({ { id = "abc", title = "t" } })
  eq(out, "abc t")
end)

case("format_brief", function()
  local out = h.format_brief({ { id = "abc", title = "t" } })
  eq(out, "Recent sessions:\n- abc t")
end)

case("fts_query builds prefix AND terms", function()
  eq(h.fts_query("merge queue failed"), "merge* AND queue* AND failed*")
  eq(h.fts_query(""), nil)
  eq(h.fts_query("  ***  "), nil)
end)

case("role_of and format_hits/read", function()
  eq(h.role_of({ role = "user" }), "user")
  local hits = h.format_hits({ { session_id = "s1", idx = 2, role = "user", snippet = "hello world" } }, "hello")
  assert(hits:find("s1:2", 1, true), hits)
  assert(hits:find("[user]", 1, true), hits)
  local read = h.format_read({ { idx = 1, role = "user", text = "hi" } }, "s1", 1)
  assert(read:find("1 [user]: hi", 1, true), read)
end)

if #failures > 0 then
  error(table.concat(failures, "\n"))
end
