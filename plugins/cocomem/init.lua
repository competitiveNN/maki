local h = require("cocomem_helpers")
local Toast = require("maki.toast")

local function notify(msg) Toast.show(msg, { title = "cocomem" }) end

local DB_NAME = "cocomem.sqlite3"
local SCHEMA = 1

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
  if #lines == 0 then lines[1] = "" end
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
  if active_win == win then active_win = nil end
end

local function project_suffix()
  local cwd = maki.uv.cwd()
  if not cwd then return nil, "cannot resolve cwd" end
  local root = maki.fs.root(cwd, ".git") or cwd
  local base = (maki.fs.basename(root) or "root")
  -- stable project id (no bit32 dependency)
  local h1, h2 = 5381, 2166136261
  for i = 1, #root do
    local b = string.byte(root, i)
    h1 = (h1 * 33 + b) % 4294967296
    h2 = (h2 * 16777619 + b) % 4294967296
  end
  local id = string.format("%08x%08x", h2, h1)
  return "projects/" .. base .. "-" .. id .. "/cocomem", nil
end

local function db_path()
  local state = maki.env.state_dir()
  if not state then return nil, "cannot resolve state dir" end
  local suffix, err = project_suffix()
  if not suffix then return nil, err end
  local dir = maki.fs.joinpath(state, suffix)
  local _, merr = maki.fs.mkdir(dir, { parents = true })
  if merr and not maki.fs.exists(dir) then return nil, "mkdir: " .. tostring(merr) end
  return maki.fs.joinpath(dir, DB_NAME), nil
end

local function q(db, sql, params)
  local rows, err = db:query(sql, params or {})
  if not rows and err then return nil, err end
  return rows or {}, nil
end

local function exec(db, sql, params)
  local ok, err = db:execute(sql, params or {})
  if ok == nil and err then return nil, err end
  return ok, nil
end

local function scalar(rows)
  local r = rows and rows[1]
  if type(r) ~= "table" then return nil end
  return r[1]
end

local function ensure_schema(db)
  local stmts = {
    "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY, title TEXT, updated_at INTEGER, message_count INTEGER, indexed_at INTEGER)",
    "CREATE TABLE IF NOT EXISTS messages(session_id TEXT NOT NULL, idx INTEGER NOT NULL, role TEXT, text TEXT, PRIMARY KEY(session_id, idx))",
    "CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id)",
  }
  pcall(q, db, "PRAGMA journal_mode=WAL")
  for _, s in ipairs(stmts) do
    local _, err = exec(db, s)
    if err then return nil, err end
  end
  local _, ferr = exec(db, "CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(text, content='messages', content_rowid='rowid', tokenize='unicode61')")
  if ferr then return nil, "fts5 unavailable: " .. tostring(ferr) end
  local triggers = {
    "CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN INSERT INTO messages_fts(rowid, text) VALUES (new.rowid, new.text); END",
    "CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN INSERT INTO messages_fts(messages_fts, rowid, text) VALUES('delete', old.rowid, old.text); END",
    "CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN INSERT INTO messages_fts(messages_fts, rowid, text) VALUES('delete', old.rowid, old.text); INSERT INTO messages_fts(rowid, text) VALUES (new.rowid, new.text); END",
  }
  for _, s in ipairs(triggers) do
    local _, err = exec(db, s)
    if err then return nil, err end
  end
  local _, err = exec(db, "INSERT OR REPLACE INTO meta(key,value) VALUES('schema_version', ?)", { tostring(SCHEMA) })
  if err then return nil, err end
  return true
end

local function get_meta(db, key)
  local rows, err = q(db, "SELECT value FROM meta WHERE key = ?", { key })
  if err then return nil, err end
  return scalar(rows)
end

local function set_meta(db, key, value)
  return exec(db, "INSERT OR REPLACE INTO meta(key,value) VALUES(?,?)", { key, tostring(value) })
end

local function open_db()
  local path, err = db_path()
  if not path then return nil, err end
  local db, oerr = maki.db.open(path)
  if not db then return nil, "db open: " .. tostring(oerr) end
  local ok, serr = ensure_schema(db)
  if not ok then db:close(); return nil, serr end
  return db, path
end

local function index_session(db, s)
  local sid = s.id
  if not sid or sid == "" then return 0, nil end
  local updated = tonumber(s.updated_at) or 0
  local rows, err = q(db, "SELECT updated_at, indexed_at FROM sessions WHERE id = ?", { sid })
  if err then return 0, err end
  local ex = rows[1]
  if ex and tonumber(ex[2]) ~= nil and tonumber(ex[1]) == updated and tonumber(ex[2]) >= updated then
    return 0, nil
  end
  local msgs, merr = maki.session.messages({ session = sid })
  if merr then return 0, "messages " .. tostring(sid) .. ": " .. tostring(merr) end
  msgs = msgs or {}
  local _, derr = exec(db, "DELETE FROM messages WHERE session_id = ?", { sid })
  if derr then return 0, derr end
  local n = 0
  for i, m in ipairs(msgs) do
    local text = h.message_text(m)
    if text ~= "" then
      local _, ierr = exec(db, "INSERT INTO messages(session_id, idx, role, text) VALUES(?,?,?,?)",
        { sid, i, h.role_of(m), text })
      if ierr then return 0, ierr end
      n = n + 1
    end
  end
  local _, uerr = exec(db, "INSERT OR REPLACE INTO sessions(id,title,updated_at,message_count,indexed_at) VALUES(?,?,?,?,?)",
    { sid, tostring(s.title or ""), updated, #msgs, os.time() })
  if uerr then return 0, uerr end
  return n, nil
end

local function index_all(db)
  local stored, err = maki.session.list()
  if err then return nil, "session.list: " .. tostring(err) end
  stored = stored or {}
  local indexed, msgs_n, errs = 0, 0, {}
  for _, s in ipairs(stored) do
    local n, ierr = index_session(db, s)
    if ierr then
      errs[#errs + 1] = tostring(ierr)
    elseif n > 0 then
      indexed = indexed + 1
      msgs_n = msgs_n + n
    end
  end
  set_meta(db, "last_index_at", os.time())
  return { sessions = #stored, indexed = indexed, messages = msgs_n, errors = errs }, nil
end

local function ensure_indexed(db)
  local last = tonumber(get_meta(db, "last_index_at") or "0") or 0
  if os.time() - last < 30 then return true, nil end
  local _, err = index_all(db)
  if err then return nil, err end
  return true, nil
end

local function cmd_sessions(db)
  local _, err = ensure_indexed(db)
  if err then return "error: " .. tostring(err) end
  local rows, qerr = q(db, "SELECT id, title, message_count FROM sessions ORDER BY updated_at DESC LIMIT 200")
  if qerr then return "error: " .. qerr end
  return h.format_sessions(rows)
end

local function cmd_search(db, query)
  query = tostring(query or "")
  if query == "" then return "error: search query is required" end
  local _, err = ensure_indexed(db)
  if err then return "error: " .. tostring(err) end
  local rows, qerr
  local fts = h.fts_query(query)
  if fts then
    rows, qerr = q(db, [[
      SELECT m.session_id, m.idx, m.role, snippet(messages_fts, 0, '[', ']', ' ... ', 16), m.text
      FROM messages_fts
      JOIN messages m ON m.rowid = messages_fts.rowid
      WHERE messages_fts MATCH ?
      ORDER BY rank LIMIT 30
    ]], { fts })
    if qerr then rows = nil end -- fall back
  end
  if not rows then
    local like = "%" .. query:lower() .. "%"
    rows, qerr = q(db, [[
      SELECT session_id, idx, role, text, text FROM messages
      WHERE lower(text) LIKE ? ORDER BY rowid DESC LIMIT 30
    ]], { like })
  end
  if qerr then return "error: " .. qerr end
  local filtered = {}
  for _, r in ipairs(rows or {}) do
    local text = tostring(r[5] or r.text or r[4] or "")
    if h.matches(text, query) then
      filtered[#filtered + 1] = { session_id = r[1], idx = r[2], role = r[3], snippet = r[4], text = text }
    end
  end
  if #filtered == 0 then return "no matches" end
  local lines = {}
  for _, r in ipairs(filtered) do
    lines[#lines + 1] = tostring(r.session_id) .. ":" .. tostring(r.idx) .. " [" .. tostring(r.role) .. "] " .. h.snippet(tostring(r.snippet or r.text), query, 160)
  end
  return table.concat(lines, "\n")
end

local function resolve_session_id(db, sid)
  local rows, err = q(db, "SELECT id FROM sessions WHERE id = ? OR id LIKE ? ORDER BY updated_at DESC LIMIT 2", { sid, sid .. "%" })
  if err then return nil, err end
  if not rows or not rows[1] then return sid, nil end
  if rows[2] then return nil, "ambiguous session id prefix '" .. sid .. "'" end
  return rows[1][1], nil
end

local function cmd_read(db, session_id, index)
  if not session_id or session_id == "" then return "error: session id is required" end
  local _, err = ensure_indexed(db)
  if err then return "error: " .. tostring(err) end
  local sid, rerr = resolve_session_id(db, session_id)
  if not sid then return "error: " .. rerr end
  local around = tonumber(index) or 1
  local lo, hi = math.max(1, around - 3), around + 3
  local rows, qerr = q(db, "SELECT idx, role, text FROM messages WHERE session_id = ? AND idx >= ? AND idx <= ? ORDER BY idx", { sid, lo, hi })
  if qerr then return "error: " .. qerr end
  local out = {}
  for _, r in ipairs(rows or {}) do out[#out + 1] = { idx = r[1], role = r[2], text = r[3] } end
  if #out == 0 then
    local live, lerr = maki.session.messages({ session = sid })
    if not lerr and live then
      for i = lo, math.min(#live, hi) do
        out[#out + 1] = { idx = i, role = h.role_of(live[i]), text = h.message_text(live[i]) }
      end
    end
  end
  if #out == 0 then return "no messages for " .. tostring(sid) end
  local lines = { "session " .. tostring(sid) .. " (around " .. tostring(around) .. "):" }
  for _, r in ipairs(out) do
    lines[#lines + 1] = tostring(r.idx) .. " [" .. tostring(r.role) .. "]: " .. tostring(r.text)
  end
  return table.concat(lines, "\n")
end

local function cmd_brief(db)
  local _, err = ensure_indexed(db)
  if err then return "error: " .. tostring(err) end
  local rows, qerr = q(db, "SELECT id, title, message_count FROM sessions ORDER BY updated_at DESC LIMIT 10")
  if qerr then return "error: " .. qerr end
  return h.format_brief(rows)
end

local function cmd_status(db, path)
  local srows, e1 = q(db, "SELECT COUNT(*) FROM sessions")
  if e1 then return "error: " .. e1 end
  local mrows, e2 = q(db, "SELECT COUNT(*) FROM messages")
  if e2 then return "error: " .. e2 end
  local last = get_meta(db, "last_index_at") or "never"
  return table.concat({
    "cocomem status",
    "db: " .. tostring(path),
    "sessions_indexed: " .. tostring(scalar(srows) or 0),
    "messages_indexed: " .. tostring(scalar(mrows) or 0),
    "last_index_at: " .. tostring(last),
    "schema: " .. tostring(get_meta(db, "schema_version") or "?"),
  }, "\n")
end

local function cmd_describe()
  return table.concat({
    "cocomem index (SQLite/FTS5, per-project)",
    "tables:",
    "  sessions(id TEXT PK, title TEXT, updated_at INT, message_count INT, indexed_at INT)",
    "  messages(session_id TEXT, idx INT, role TEXT, text TEXT, PK(session_id,idx))",
    "  messages_fts(text)  -- FTS5 over messages.text",
    "  meta(key TEXT PK, value TEXT)",
    "notes: index is built from maki.session.list/messages(); search uses FTS5 with LIKE fallback.",
  }, "\n")
end

local function cmd_index(db)
  local res, err = index_all(db)
  if err then return "error: " .. tostring(err) end
  local msg = string.format("indexed %d/%d sessions (%d messages)", res.indexed, res.sessions, res.messages)
  if #res.errors > 0 then
    msg = msg .. "\nerrors:\n- " .. table.concat(res.errors, "\n- ")
  end
  return msg
end

local function cmd_query(db, sql)
  sql = tostring(sql or "")
  if sql == "" then return "error: SQL is required" end
  local l = sql:lower():gsub("^%s+", "")
  if not (l:match("^select") or l:match("^with") or l:match("^pragma") or l:match("^explain")) then
    return "error: only read-only SQL (SELECT/WITH/PRAGMA/EXPLAIN) is allowed"
  end
  local rows, err = q(db, sql)
  if err then return "error: " .. err end
  local out = {}
  for i, r in ipairs(rows or {}) do
    if i > 100 then out[#out + 1] = "... (" .. (#rows - 100) .. " more rows)"; break end
    local parts = {}
    for j = 1, #r do parts[#parts + 1] = tostring(r[j]) end
    out[#out + 1] = table.concat(parts, " | ")
  end
  if #out == 0 then return "(no rows)" end
  return table.concat(out, "\n")
end

local function execute(input)
  local db, path_or_err = open_db()
  if not db then return "error: " .. tostring(path_or_err) end
  local cmd = (input or {}).command
  local out
  if cmd == "sessions" then out = cmd_sessions(db)
  elseif cmd == "search" then out = cmd_search(db, (input or {}).query or "")
  elseif cmd == "read" then out = cmd_read(db, (input or {}).session, (input or {}).index)
  elseif cmd == "brief" then out = cmd_brief(db)
  elseif cmd == "status" then out = cmd_status(db, path_or_err)
  elseif cmd == "index" then out = cmd_index(db)
  elseif cmd == "describe" then out = cmd_describe()
  elseif cmd == "query" then out = cmd_query(db, (input or {}).sql or (input or {}).query or "")
  else out = "unknown command: " .. tostring(cmd) end
  db:close()
  return out
end

maki.api.register_tool({
  name = "cocomem",
  description = "Search/read indexed maki session history (local SQLite + FTS5; cocomem-style memory over session logs).\n\n"
    .. "- search: FTS/keyword search over indexed session messages.\n"
    .. "- read: show messages around an index in a session.\n"
    .. "- sessions: list indexed sessions.\n"
    .. "- brief: recent-session summary.\n"
    .. "- index: (re)index sessions now.\n"
    .. "- status: index/db status.\n"
    .. "- query: read-only SQL (SELECT/WITH/PRAGMA/EXPLAIN).\n"
    .. "- describe: show index schema.",
  schema = {
    type = "object",
    properties = {
      command = {
        type = "string",
        enum = { "search", "read", "sessions", "brief", "index", "status", "query", "describe" },
        description = "search|read|sessions|brief|index|status|query|describe",
        required = true,
      },
      query = { type = "string", description = "Search words, or SQL for query." },
      session = { type = "string", description = "Session id (or unique prefix) for read." },
      index = { type = "integer", description = "Message index for read." },
      sql = { type = "string", description = "Read-only SQL for query command." },
    },
  },
  header = function(input)
    local cmd = input.command or ""
    if cmd == "search" then return "search " .. tostring(input.query or "") end
    if cmd == "read" then return "read " .. tostring(input.session or "") end
    return cmd
  end,
  handler = function(input, ctx)
    local out = execute(input or {})
    if type(out) == "string" and out:match("^error:") then
      return { llm_output = out, is_error = true }
    end
    return { llm_output = out }
  end,
})

maki.api.register_command({
  name = "/cocomem",
  description = "Session memory: /cocomem [sessions|search <q>|read <id> [i]|brief|index|status|describe|query <sql>]",
  nargs = "*",
  handler = function(opts)
    opts = opts or {}
    local args = opts.args or ""
    local parts = {}
    for w in string.gmatch(args, "%S+") do parts[#parts + 1] = w end
    local sub = parts[1] or "sessions"
    local input = { command = sub }
    if sub == "search" then
      input.query = table.concat(parts, " ", 2)
    elseif sub == "read" then
      input.session = parts[2]
      input.index = tonumber(parts[3])
    elseif sub == "query" then
      input.sql = args:match("^%s*%S+%s+(.+)$") or ""
    elseif sub == "describe" then
      input.command = "describe"
    elseif sub ~= "sessions" and sub ~= "brief" and sub ~= "index" and sub ~= "status" then
      show("usage: /cocomem [sessions|search <query>|read <id> [index]|brief|index|status|describe|query <sql>]")
      return
    end
    local out = execute(input)
    if type(out) == "string" then
      show(out)
      if out:match("^error:") then notify(out) end
    end
  end,
})
