-- The enabled_providers option is a comma-separated list of backend names, or
-- blank to mean "all of them". A blank export is a truthy string in Lua, so the
-- empty check lives here rather than at the call site.
local function trim(s)
  return (tostring(s or ""):match("^%s*(.-)%s*$"))
end

local function is_enabled(enabled_providers, name)
  local list = trim(enabled_providers)
  if list == "" then
    return true
  end
  local wanted = trim(tostring(name or "")):lower()
  for entry in string.gmatch(list, "([^,]+)") do
    if trim(entry):lower() == wanted then
      return true
    end
  end
  return false
end

return { is_enabled = is_enabled, trim = trim }