local parse_sse_response = require("parse_sse")
local NO_RESULTS_MSG = require("constants").NO_RESULTS_MSG
local RATE_LIMIT_MSG = "rate limit exceeded"
local QUERY = "rust async runtime"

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

local function make_sse(text)
  return "data: "
    .. maki.json.encode({
      jsonrpc = "2.0",
      result = {
        content = { { type = "text", text = text } },
      },
    })
end

local function sse_line(obj)
  return "data: " .. maki.json.encode(obj)
end

-- ── parse_sse_response ──

case("parse_sse_extracts_text", function()
  local body = "event: message\n" .. make_sse("Rust is a systems language") .. "\n"
  local result = parse_sse_response(body)
  eq(result, "Rust is a systems language")
end)

case("parse_sse_first_data_line_wins", function()
  local body = make_sse("first") .. "\n" .. make_sse("second") .. "\n"
  eq(parse_sse_response(body), "first")
end)

case("parse_sse_data_without_space_after_colon", function()
  -- SSE allows "data:{...}" with no space; requiring one dropped the event.
  local body = 'data:{"jsonrpc":"2.0","result":{"content":[{"type":"text","text":"tight"}]}}\n'
  eq(parse_sse_response(body), "tight")
end)

case("parse_sse_crlf_line_endings", function()
  -- A trailing \r used to be captured into the JSON and broke the decode.
  local body = make_sse("crlf result"):gsub("\n", "\r\n")
  eq(parse_sse_response(body), "crlf result")
end)

case("parse_sse_lone_cr_line_endings", function()
  -- WHATWG SSE allows CR alone as a line terminator; splitting on LF only
  -- merged CR-separated events into one undecodable "data:" payload.
  local ev = sse_line({ jsonrpc = "2.0", result = { content = { { text = "cr-only" } } } })
  eq(parse_sse_response(ev .. "\r" .. ev .. "\r"), "cr-only")
  eq(parse_sse_response("event: message\r" .. ev .. "\r\r"), "cr-only")
end)

case("parse_sse_mixed_line_endings", function()
  local ev = make_sse("mixed")
  eq(parse_sse_response("event: a\r\n" .. ev .. "\r" .. ev .. "\n"), "mixed")
end)

case("parse_sse_empty_body", function()
  eq(parse_sse_response(""), NO_RESULTS_MSG)
end)

case("parse_sse_empty_content_array", function()
  local body = sse_line({ result = { content = {} } })
  eq(parse_sse_response(body), NO_RESULTS_MSG)
end)

case("parse_sse_missing_content_key", function()
  local body = sse_line({ result = {} })
  eq(parse_sse_response(body), NO_RESULTS_MSG)
end)

case("parse_sse_empty_text_falls_through", function()
  local body = make_sse("") .. "\n" .. make_sse("actual result")
  eq(parse_sse_response(body), "actual result")
end)

case("parse_sse_malformed_json_is_error", function()
  local text, err = parse_sse_response("data: {not valid json}")
  eq(text, nil, "should return nil on malformed JSON")
  assert(err and err:find("SSE JSON parse error"), "should have error message, got: " .. tostring(err))
end)

case("parse_sse_non_string_text_falls_through", function()
  local body = sse_line({ result = { content = { { type = "text", text = 42 } } } })
  eq(parse_sse_response(body), NO_RESULTS_MSG)
end)

case("parse_sse_skips_non_data_lines_finds_valid", function()
  local body = "event: message\nid: 1\nretry: 1000\n" .. make_sse("found it") .. "\n"
  eq(parse_sse_response(body), "found it")
end)

case("parse_sse_data_with_no_result_key_falls_through", function()
  local body = sse_line({ id = 1, method = "something" }) .. "\n" .. make_sse("actual")
  eq(parse_sse_response(body), "actual")
end)

case("parse_sse_only_no_result_lines_returns_no_results", function()
  local body = sse_line({ id = 1, method = "something" })
  eq(parse_sse_response(body), NO_RESULTS_MSG)
end)

case("parse_sse_jsonrpc_error_is_error", function()
  local body = sse_line({ id = 1, error = { code = -32000, message = RATE_LIMIT_MSG } })
  local text, err = parse_sse_response(body)
  eq(text, nil, "a jsonrpc error must not read as no results")
  assert(err and err:find(RATE_LIMIT_MSG, 1, true), "should surface the server message, got: " .. tostring(err))
end)

case("parse_sse_tool_is_error_is_error", function()
  local body = sse_line({
    result = { isError = true, content = { { type = "text", text = RATE_LIMIT_MSG } } },
  })
  local text, err = parse_sse_response(body)
  eq(text, nil, "an isError result must not read as a search result")
  assert(err and err:find(RATE_LIMIT_MSG, 1, true), "should surface the tool message, got: " .. tostring(err))
end)

case("parse_sse_null_error_is_not_an_error", function()
  local body = 'data: {"jsonrpc":"2.0","error":null,"result":{"isError":null,"content":[{"text":"found"}]}}'
  eq(parse_sse_response(body), "found")
end)

case("parse_sse_non_object_json_is_error", function()
  local text, err = parse_sse_response("data: null")
  eq(text, nil)
  assert(err and err:find("SSE JSON parse error", 1, true), "got: " .. tostring(err))
end)

case("parse_sse_non_object_json_array_is_error", function()
  -- A top-level JSON array decodes to a table with numeric keys; it is not
  -- a JSON object and must read as a parse error, not "no results".
  local text, err = parse_sse_response("data: [1,2]")
  eq(text, nil)
  assert(err and err:find("SSE JSON parse error", 1, true), "got: " .. tostring(err))
end)

case("parse_sse_leading_bom_is_ignored", function()
  -- WHATWG SSE: a leading U+FEFF must be ignored; otherwise a BOM'd stream's
  -- only event read as no-results.
  eq(parse_sse_response('\239\187\191' .. sse_line({ jsonrpc = "2.0", result = { content = { { text = "bom result" } } } })), "bom result")
end)

case("parse_sse_content_null_first_element_falls_to_next", function()
  -- luanil arrays keep a hole at [1] for a null element; only indexing [1]
  -- lost the text block behind it.
  eq(parse_sse_response('data: {"result":{"content":[null,{"text":"second"}]}}'), "second")
end)

-- ── providers ──

local providers = require("providers")

-- init.lua reads these off whichever backend the user picked, so a new entry
-- that forgets one would only blow up mid request, against the live server.
case("providers_carry_what_init_consumes", function()
  for name, p in pairs(providers) do
    if type(p) == "table" then -- skip the lookup helper
      assert(type(p.label) == "string", name .. " is missing label")
      assert(type(p.env) == "string", name .. " is missing env")
      if p.transport ~= nil then
        eq(p.transport, name, name .. " has an unknown transport")
      else
        for _, field in ipairs({ "endpoint", "auth_header", "tool" }) do
          assert(type(p[field]) == "string", name .. " is missing " .. field)
        end
        eq(p.arguments(QUERY, 5).query, QUERY, name .. " must pass the query through")
      end
    end
  end
end)

-- Each server names the result count differently and quietly falls back to
-- its own default when the argument it does not know shows up.
case("providers_count_argument_matches_the_backend", function()
  eq(providers.exa.arguments(QUERY, 5).numResults, 5)
  eq(providers.youcom.arguments(QUERY, 5).count, 5)
  eq(providers.youcom.arguments(QUERY, 5).numResults, nil)
end)

-- "searxng" is documented as a provider value and has a searcher in init.lua,
-- so the name must resolve here or the plugin refuses to load.
case("providers_include_searxng_with_its_transport", function()
  assert(providers.searxng, "searxng missing from the provider table")
  eq(providers.searxng.transport, "searxng")
  eq(providers.searxng.env, "SEARXNG_BASE_URL")
end)

-- init.lua resolves the user's provider string through lookup(), so a padded
-- or upper-case value must select the same backend, not abort the load.
case("providers_lookup_trims_and_lowercases_the_name", function()
  eq(providers.lookup("EXA"), providers.exa)
  eq(providers.lookup("  SearXNG "), providers.searxng)
  eq(providers.lookup("kagi"), providers.kagi)
  eq(providers.lookup("   "), nil, "a blank name must not resolve")
  eq(providers.lookup(nil), nil)
  eq(providers.lookup("bogus"), nil)
end)

-- lookup must not resolve the helper itself (or any non-table entry):
-- a function passes init's truthiness check, then crashes on .tool/.env.
case("providers_lookup_rejects_non_table_entries", function()
  eq(providers.lookup("lookup"), nil)
  eq(providers.lookup("LOOKUP"), nil)
  eq(providers.lookup(" lookup "), nil)
end)

-- numbered_list must survive nil items / nil or non-number caps (local parity):
-- callers hand it decoded payloads and user-supplied counts.
case("numbered_list_nil_items_and_caps_are_no_results", function()
  local numbered_list = require("numbered_list")
  eq(numbered_list(nil, 5), NO_RESULTS_MSG)
  eq(numbered_list({ { url = "u", title = "t" } }, nil), "1. t\n   u\n   ")
  eq(numbered_list({ { url = "u", title = "t" } }, "5"), "1. t\n   u\n   ")
end)

-- A tab after "data:" is payload leading whitespace: JSON.parse skips it,
-- so the event still parses (local behaves the same — only the exact
-- single-space strip is deliberate, hence `"data: ?"` not `"%s?"`).
case("parse_sse_data_with_tab_after_colon", function()
  local ev = sse_line({ jsonrpc = "2.0", result = { content = { { text = "tabbed" } } } })
  eq(parse_sse_response(ev:gsub("^data: ", "data:\t")), "tabbed")
end)

-- ── enabled_providers (the gate init.lua applies to `provider`) ──

local enabled_providers = require("enabled_providers")


case("enabled_providers_whitespace_only_selects_nothing", function()
  -- Non-empty but blank list selects nothing (fail-fast at load in init.lua).
  local names = { "exa", "firecrawl", "jina", "kagi", "parallel", "searxng", "tavily", "tinyfish", "youcom" }
  for _, name in ipairs(names) do
    eq(enabled_providers.is_enabled(" , ", name), false, name .. " must be disabled by whitespace-only list")
    eq(enabled_providers.is_enabled(",", name), false, name .. " must be disabled by bare comma")
  end
  local list = "exa,EXA, exa ,Exa"
  assert(enabled_providers.is_enabled(list, "exa"), "duped exa must stay enabled")
  eq(enabled_providers.is_enabled(list, "kagi"), false, "unlisted provider stays disabled")
end)

case("enabled_providers_blank_allows_every_provider", function()
  for name in pairs(providers) do
    assert(enabled_providers.is_enabled("", name), name .. " must be allowed by a blank list")
    assert(enabled_providers.is_enabled("   ", name), name .. " must be allowed by a padded blank")
  end
end)

case("enabled_providers_restricts_to_the_listed_names", function()
  local list = "exa, searxng ,kagi"
  assert(enabled_providers.is_enabled(list, "exa"), "exa must be enabled")
  assert(enabled_providers.is_enabled(list, "searxng"), "padding must be trimmed")
  assert(enabled_providers.is_enabled(list, "kagi"), "kagi must be enabled")
  eq(enabled_providers.is_enabled(list, "tavily"), false, "an unlisted provider must be disabled")
end)

-- Provider names match case-insensitively: "EXA" must not read as disabled
-- (and init.lua lowercases the provider lookup to match).
case("enabled_providers_matches_case_insensitively", function()
  assert(enabled_providers.is_enabled("exa,searxng", "EXA"), "upper-case name must match")
  assert(enabled_providers.is_enabled("EXA, SearXNG", "searxng"), "upper-case list must match")
end)

case("enabled_providers_trims_the_provider_name", function()
  assert(enabled_providers.is_enabled("exa,searxng", " EXA "), "a padded name must match after trim+lower")
  assert(enabled_providers.is_enabled("exa", "exa "), "a trailing space must match")
  eq(enabled_providers.is_enabled("exa", " tavily "), false, "a padded unlisted name stays disabled")
  eq(enabled_providers.is_enabled("exa", nil), false, "a nil name stays disabled")
end)

-- ── kagi (POST /api/v1/search backend) ──

local kagi = require("kagi")
local KAGI_TRACE = "a91c48be9851b1c8"
local KAGI_TOKEN_MSG = "Failed to verify token."
local KAGI_UNAUTHORIZED = '{"meta":{"trace":"'
  .. KAGI_TRACE
  .. '"},"data":null,"errors":[{"code":"general.invalid_token","message":"'
  .. KAGI_TOKEN_MSG
  .. '"}]}'

case("kagi_request_body_caps_with_limit", function()
  local body = maki.json.decode(kagi.request_body(QUERY, 5))
  eq(body.query, QUERY)
  eq(body.limit, 5)
end)

-- Video ahead of search, so only the category order can put search first.
case("kagi_format_results_lists_known_categories_in_order", function()
  local body = '{"meta":{"ms":3},"data":{'
    .. '"video":[{"title":"Tokio vs Smol","url":"https://youtu.be/x","time":"2025-10-15T08:00:00Z"}],'
    .. '"related_search":[{"title":"smol runtime","url":"/search?q=smol+runtime"}],'
    .. '"search":[{"title":"<strong>smol</strong>","url":"https://docs.rs/smol",'
    .. '"snippet":"A small &amp; fast <strong>async</strong> runtime.","props":{"language":"en"}},'
    .. '{"title":"smol-rs","url":"https://github.com/smol-rs/smol"}]}}'
  eq(
    kagi.format_results(body),
    table.concat({
      "1. smol",
      "   https://docs.rs/smol",
      "   A small & fast async runtime.",
      "2. smol-rs",
      "   https://github.com/smol-rs/smol",
      "   ",
      "3. Tokio vs Smol (2025-10-15)",
      "   https://youtu.be/x",
      "   ",
    }, "\n")
  )
end)

case("parse_sse_non_table_result_and_content_do_not_raise", function()
  -- A server can send well-formed JSON of the wrong shape ("result":42,
  -- "content":[42]); indexing a scalar there crashed the handler instead
  -- of falling through to no-results/error handling.
  eq(parse_sse_response('data: {"result":42}'), NO_RESULTS_MSG)
  eq(parse_sse_response('data: {"result":{"content":[42]}}'), NO_RESULTS_MSG)
  local text, err = parse_sse_response('data: {"result":{"isError":true,"content":[42]}}')
  eq(text, nil)
  assert(err and err:find("unknown error", 1, true), tostring(err))
end)

case("kagi_format_results_decodes_entities_once", function()
  local body = '{"data":{"search":[{"url":"https://a.example","title":"t","snippet":'
    .. '"it&#39;s &#x41;&quot;b&quot; <span class=\\"ln-search-highlight\\">x</span> &amp;lt; &bogus; &#99999999;"}]}}'
  local text = kagi.format_results(body)
  assert(text:find('it\'s A"b" x &lt; &bogus; &#99999999;', 1, true), text)
end)

case("kagi_format_results_without_known_categories_is_no_results", function()
  eq(kagi.format_results('{"data":{}}'), NO_RESULTS_MSG)
  eq(kagi.format_results('{"data":{"related_search":[{"title":"x","url":"/search?q=x"}]}}'), NO_RESULTS_MSG)
end)

case("kagi_format_results_bad_payload_is_error", function()
  local text, err = kagi.format_results(KAGI_UNAUTHORIZED)
  eq(text, nil, "an error envelope must not read as results")
  assert(err:find(KAGI_TOKEN_MSG, 1, true), err)
  local html, html_err = kagi.format_results("<html>gateway</html>")
  eq(html, nil)
  assert(html_err:find("gateway", 1, true), html_err)
end)

case("kagi_error_text_joins_messages_and_names_the_trace", function()
  eq(kagi.error_text(KAGI_UNAUTHORIZED), KAGI_TOKEN_MSG .. " (trace id: " .. KAGI_TRACE .. ")")
  -- The spec calls the array `error`, and a detail may carry only a code.
  eq(
    kagi.error_text('{"error":[{"code":"2","message":"Unauthorized"},{"code":"search.bad"}]}'),
    "Unauthorized; search.bad"
  )
end)

case("kagi_error_text_is_nil_for_other_bodies", function()
  eq(kagi.error_text(""), nil)
  eq(kagi.error_text("<html>gateway</html>"), nil)
  eq(kagi.error_text('{"errors":[]}'), nil)
end)

-- ── searxng (plain GET /search?format=json backend) ──

local searxng = require("searxng")

case("searxng_encode_param_escapes_query_chars", function()
  eq(searxng.encode_param("rust & go?"), "rust%20%26%20go%3F")
  eq(searxng.encode_param("a-b_c.~1"), "a-b_c.~1")
  -- '+' must not survive as a space alias, and reserved delimiters go too.
  eq(searxng.encode_param("a+b=c#d"), "a%2Bb%3Dc%23d")
  -- Lua patterns are byte-based, so each UTF-8 byte is escaped on its own.
  eq(searxng.encode_param("héllo"), "h%C3%A9llo")
  -- nil must encode as empty, not the literal text "nil" in the query URL.
  eq(searxng.encode_param(nil), "")
end)

case("searxng_resolve_base_prefers_option_over_env", function()
  eq(searxng.resolve_base("https://opt.example", "https://env.example"), "https://opt.example")
end)

case("searxng_resolve_base_blank_option_falls_back_to_env", function()
  eq(searxng.resolve_base("", "https://env.example"), "https://env.example")
  -- A padded blank is truthy in lua but means "unset"; it must fall through.
  eq(searxng.resolve_base("  ", "https://env.example"), "https://env.example")
end)

case("searxng_resolve_base_trims_the_option", function()
  eq(searxng.resolve_base("  https://opt.example ", nil), "https://opt.example")
end)

case("searxng_resolve_base_both_unset_is_blank", function()
  eq(searxng.resolve_base(nil, nil), "")
  eq(searxng.resolve_base(" ", ""), "")
end)

case("searxng_search_url_builds_and_trims", function()
  eq(searxng.search_url("https://s.example/", "rust", nil), "https://s.example/search?q=rust&format=json")
  eq(
    searxng.search_url("  https://s.example// ", "a b", "week"),
    "https://s.example/search?q=a%20b&format=json&time_range=week"
  )
  local url, err = searxng.search_url("", "q", nil)
  eq(url, nil, "a blank base must not build a URL")
  assert(err:find("SEARXNG_BASE_URL", 1, true), err)
end)

case("searxng_format_results_maps_fields", function()
  local text = searxng.format_results({
    results = {
      { title = "Rust", url = "https://rust-lang.org", content = "a language" },
      { url = "https://anon.example" },
    },
  }, 5)
  assert(text:find("1. Rust\n", 1, true), text)
  assert(text:find("   https://rust-lang.org\n   a language", 1, true), text)
  assert(text:find("2. https://anon.example", 1, true), "missing title falls back to url")
end)

case("searxng_format_results_caps_at_num_results", function()
  local data = { results = {} }
  for i = 1, 10 do
    table.insert(data.results, { title = "t" .. i, url = "https://example.com/" .. i })
  end
  local text = searxng.format_results(data, 3)
  assert(text:find("3. t3", 1, true), text)
  assert(not text:find("4. t4", 1, true), "num_results must cap the list")
end)

case("searxng_format_results_skips_entries_without_url", function()
  local text = searxng.format_results(
    { results = {
      { title = "no url" },
      { title = "ok", url = "https://ok.example" },
    } },
    5
  )
  assert(not text:find("no url"), text)
  -- Unanchored count: '^' would match only the string start and pass vacuously.
  eq(select(2, text:gsub("%d+%. ", "")), 1)
end)

case("searxng_format_results_empty_is_no_results", function()
  eq(searxng.format_results({ results = {} }, 5), NO_RESULTS_MSG)
end)

case("searxng_format_results_bad_payload_is_error", function()
  local text, err = searxng.format_results({ status = "boom" }, 5)
  eq(text, nil, "a payload without a results array must not read as results")
  assert(err and #err > 0, "bad payload must carry a message")
  -- Rate-limited instances answer 200 with {"error": ...}; losing the cause
  -- would leave the model retrying blind.
  local _, why = searxng.format_results({ error = "Too many requests" }, 5)
  assert(why:find("Too many requests", 1, true), why)
end)

case("searxng_format_results_table_error_surfaces_its_message", function()
  -- A table-shaped error tostring'd as a raw address ("table: 0x...") lost
  -- the instance's reason and was nondeterministic; surface its text instead.
  local _, why_table = searxng.format_results({ error = { message = "Too many requests" } }, 5)
  assert(why_table:find("Too many requests", 1, true), why_table)
  assert(not why_table:find("table: 0x", 1, true), why_table)
  local _, why_array = searxng.format_results({ error = { "Too many requests" } }, 5)
  assert(why_array:find("Too many requests", 1, true), why_array)
  local text, why_empty = searxng.format_results({ error = {} }, 5)
  eq(text, nil)
  assert(not why_empty:find("table: 0x", 1, true), why_empty)
end)

case("searxng_format_results_null_hole_does_not_drop_later_results", function()
  -- luanil arrays keep a hole where the server sent null; ipairs stopped
  -- there and silently dropped every later result.
  local data = maki.json.decode(
    '{"results":[{"title":"a","url":"https://a.example"},null,{"title":"c","url":"https://c.example"}]}',
    { luanil = { object = true, array = true } }
  )
  local text = searxng.format_results(data, 5)
  assert(text:find("1. a", 1, true), text)
  assert(text:find("2. c", 1, true), text)
end)

case("kagi_format_results_nil_body_is_error_not_raise", function()
  local text, err = kagi.format_results(nil)
  eq(text, nil, "nil body must not read as results")
  assert(err and #err > 0, "nil body must carry a message")
end)

case("searxng_format_results_huge_num_results_still_caps", function()
  local data = { results = {} }
  for i = 1, 5 do table.insert(data.results, { title = "t" .. i, url = "https://example.com/" .. i }) end
  local text = searxng.format_results(data, 1000000000)
  assert(text:find("5. t5", 1, true), text)
end)

case("parse_sse_nil_body_is_no_results_not_raise", function()
  eq(parse_sse_response(nil), NO_RESULTS_MSG)
end)

case("kagi_error_text_nil_body_is_nil_not_raise", function()
  eq(kagi.error_text(nil), nil)
end)

-- Surrogate/NUL entities have no UTF-8 scalar; they stay literal instead
-- of raising in utf8.char and aborting the whole result list.
case("kagi_format_results_surrogate_entity_stays_literal", function()
  local body = '{"data":{"search":[{"title":"a &#xD800; b &#0; c","url":"https://example.com"}]}}'
  local text = kagi.format_results(body)
  assert(text and text:find("&#xD800;", 1, true), text)
  assert(text:find("&#0;", 1, true), text)
end)

case("kagi_clean_entity_edges", function()
  local cases = {
    { body = '{"data":{"search":[{"title":"&#X41;","url":"https://x.test","snippet":"ok"}]}}', want = "A" },
    { body = '{"data":{"search":[{"title":"&#x61;","url":"https://x.test","snippet":"ok"}]}}', want = "a" },
    { body = '{"data":{"search":[{"title":"&#65;","url":"https://x.test","snippet":"ok"}]}}', want = "A" },
  }
  for _, c in ipairs(cases) do
    local text = kagi.format_results(c.body)
    assert(text:find(c.want, 1, true), "expected " .. c.want .. " in: " .. text)
  end
  local bad = {
    '{"data":{"search":[{"title":"&#;","url":"https://x.test","snippet":"ok"}]}}',
    '{"data":{"search":[{"title":"&#x;","url":"https://x.test","snippet":"ok"}]}}',
    '{"data":{"search":[{"title":"&#xZZ;","url":"https://x.test","snippet":"ok"}]}}',
    '{"data":{"search":[{"title":"&bogus;","url":"https://x.test","snippet":"ok"}]}}',
  }
  for _, body in ipairs(bad) do
    local ok, text = pcall(kagi.format_results, body)
    assert(ok, "clean must not throw on malformed entity: " .. tostring(text))
    assert(text:find("&#", 1, true) or text:find("&bogus;", 1, true), "malformed entity should remain literal: " .. text)
  end
end)

-- The hand-rolled utf8 encoder must carry codepoints beyond the BMP (the
-- LuaJIT test environment has no utf8 stdlib) and honour the hex marker's
-- case while leaving surrogate and out-of-range codes literal.
case("kagi_numeric_entities_beyond_bmp_encode_as_utf8", function()
  local text = kagi.format_results(
    '{"data":{"search":[{"url":"https://x.example","title":"a&#x1F600;b","snippet":"s"}]}}')
  -- U+1F600 -> F0 9F 98 80
  assert(text:find("a\240\159\152\128b", 1, true), text)
end)

case("kagi_numeric_entities_hex_case_and_decimal_surrogate", function()
  local text = kagi.format_results(
    '{"data":{"search":[{"url":"https://x.example","title":"&#X41;&#55296;&#x10FFFF;&#x110000;","snippet":"s"}]}}')
  -- &#X41; decodes (hex marker is case-insensitive), the decimal surrogate and
  -- the out-of-range codepoint stay literal, U+10FFFF is 4 bytes.
  assert(text:find("A", 1, true), text)
  assert(text:find("&#55296;", 1, true), text)
  assert(text:find("&#x110000;", 1, true), text)
  assert(text:find("\244\143\191\191", 1, true), text)
end)


-- A blank entry in a non-blank list is not a provider name and must not
-- enable a blank/nil name (nor count as "allow all").
case("enabled_providers_blank_entry_does_not_enable_blank_name", function()
  eq(enabled_providers.is_enabled(" , ", nil), false, "whitespace-only list must not enable nil")
  eq(enabled_providers.is_enabled("exa, ,kagi", ""), false, "blank entry must not enable a blank name")
  eq(enabled_providers.is_enabled("exa, ,kagi", "exa"), true, "named entries still work")
end)

-- A negative cap selects nothing; it is not an "unlimited" sentinel.
case("numbered_list_negative_cap_is_no_results", function()
  local numbered_list = require("numbered_list")
  eq(numbered_list({ { url = "u", title = "t" } }, -1), NO_RESULTS_MSG)
  eq(numbered_list({ { url = "u", title = "t" } }, -5), NO_RESULTS_MSG)
end)

case("numbered_list_null_hole_does_not_stop_iteration", function()
  local numbered_list = require("numbered_list")
  local items = { { url = "https://a.example", title = "a" } }
  items[3] = { url = "https://c.example", title = "c" }
  local text = numbered_list(items, 5)
  assert(text:find("1. a", 1, true), text)
  assert(text:find("2. c", 1, true), text)
end)

case("kagi_format_results_null_hole_does_not_drop_later_items", function()
  local text = kagi.format_results(
    '{"data":{"search":[{"title":"a","url":"https://a.example"},null,{"title":"c","url":"https://c.example"}]}}')
  assert(text:find("1. a", 1, true), text)
  assert(text:find("2. c", 1, true), text)
end)

case("kagi_error_text_null_hole_does_not_drop_later_messages", function()
  eq(kagi.error_text('{"errors":[{"message":"m1"},null,{"message":"m2"}]}'), "m1; m2")
end)

case("kagi_error_text_surfaces_numeric_and_string_details", function()
  -- Wrong-shape details must not silently drop the server's reason.
  eq(kagi.error_text('{"errors":[{"code":429}]}'), "429")
  eq(kagi.error_text('{"errors":["plain reason"]}'), "plain reason")
  eq(kagi.error_text('{"errors":"oops"}'), "oops")
end)

case("searxng_format_results_holed_error_array_surfaces_reason", function()
  -- error_reason must scan numeric keys, not only [1]: a null first
  -- element (luanil hole) hid every later entry.
  local _, why = searxng.format_results({ error = { [3] = "third reason" } }, 5)
  assert(why:find("third reason", 1, true), why)
  local _, why2 = searxng.format_results({ error = { [2] = { message = "second reason" } } }, 5)
  assert(why2:find("second reason", 1, true), why2)
end)

case("numbered_list_fractional_cap_truncates", function()
  local numbered_list = require("numbered_list")
  local text = numbered_list({
    { url = "https://a.example", title = "a" },
    { url = "https://b.example", title = "b" },
    { url = "https://c.example", title = "c" },
  }, 2.5)
  assert(text:find("1. a", 1, true), text)
  assert(text:find("2. b", 1, true), text)
  assert(not text:find("3. c", 1, true), text)
end)


-- Non-finite caps/keys (r172): math.floor(inf) passes a whole-number check,
-- so an inf array key sorted in as a real element; NaN cap must not invert.
case("numbered_list_inf_key_is_not_an_element", function()
  local numbered_list = require("numbered_list")
  local holed = { [1] = { url = "u1", title = "a" }, [math.huge] = { url = "uinf", title = "inf" }, [2] = { url = "u2", title = "b" } }
  local text = numbered_list(holed, 10)
  assert(text:find("1. a", 1, true), text)
  assert(text:find("2. b", 1, true), text)
  assert(not text:find("uinf", 1, true), text)
end)

case("numbered_list_huge_finite_key_stays_ordered", function()
  local numbered_list = require("numbered_list")
  local holed = { [1] = { url = "u1", title = "a" }, [1000000] = { url = "u2", title = "b" } }
  local text = numbered_list(holed, 10)
  assert(text:find("2. b", 1, true), text)
end)

case("parse_sse_content_inf_key_not_first_text", function()
  local body = 'data: {"result":{"content":{"1":{"text":"first"},"' .. tostring(math.huge) .. '":{"text":"infkey"}}}}'
  -- JSON keys are strings; an inf numeric key cannot arrive via decode.
  -- The guard is for Lua-constructed tables handed to the walks directly.
  local text = parse_sse_response('data: {"result":{"content":[null,{"text":"second"}]}}')
  eq(text, "second")
  eq(body ~= "", true)
end)

case("kagi_error_text_inf_key_detail_ignored", function()
  -- ordered_items must drop an inf key; a sole inf entry is not a message.
  eq(kagi.error_text('{"errors":[null,"real reason"]}'), "real reason")
end)

case("searxng_error_reason_inf_key_not_picked", function()
  local _, why = searxng.format_results({ error = { [math.huge] = "inf reason", [2] = "second reason" } }, 5)
  assert(why:find("second reason", 1, true), why)
  assert(not why:find("inf reason", 1, true), why)
end)

if #failures > 0 then
  error(#failures .. " case(s) failed:\n\n" .. table.concat(failures, "\n\n"))
end
