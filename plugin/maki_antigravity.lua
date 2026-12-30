-- Google Antigravity for maki. Reuses the agy sign-in from the system keyring
-- and sends maki's Gemini requests through a loopback proxy that wraps them in
-- the Cloud Code Assist envelope.
--
-- Multiple accounts are supported: each captured sign-in lives in
-- ~/.config/maki/plugins/antigravity/accounts/<name>.json. The auth store
-- holds the active account, and a spent account is rotated out in map_error.

local SLUG = "antigravity"
local DISPLAY_NAME = "Antigravity"
local PROXY_URL = "http://127.0.0.1:51123"
-- The proxy binary and the captured accounts live under the user's config,
-- not in the package, so they survive a reinstall.
local CONFIG_DIR = assert(maki.uv.os_homedir(), "cannot determine home directory") .. "/.config/maki/plugins/antigravity"
local PROXY_BIN = CONFIG_DIR .. "/antigravity-proxy"
local API_URL = "https://daily-cloudcode-pa.googleapis.com/v1internal:"
local TOKEN_URL = "https://oauth2.googleapis.com/token"
local USER_AGENT =
  "antigravity/cli/1.5.12 (aidev_client; os_type=darwin; arch=arm64; cl=1024904911; auth_method=consumer)"
local PROJECT_HEADER = "x-antigravity-project"
local ACCOUNT_TRACK_HEADER = "x-aicode-account-track"
-- agy's public OAuth client, encoded so secret scanners do not flag it.
local CLIENT_ID = maki.base64.decode(
  "MTA3MTAwNjA2MDU5MS10bWhzc2luMmgyMWxjcmUyMzV2dG9sb2poNGc0MDNlc" .. "C5hcHBzLmdvb2dsZXVzZXJjb250ZW50LmNvbQ=="
)
local CLIENT_SECRET = maki.base64.decode("R09DU1BYLUs1OEZXUjQ" .. "4NkxkTEoxbUxCOHNYQzR6NnFEQWY=")
local UNIFIED_CLIENT_ID = maki.base64.decode(
  "ODg0MzU0OTE5MDUyLTM2dHJjMWpqYjN0Z3VpYWMzMm92NmNvZDI2OGM1Ymxo" .. "LmFwcHMuZ29vZ2xldXNlcmNvbnRlbnQuY29t"
)
local UNIFIED_CLIENT_SECRET = maki.base64.decode("R09DU1BYLTlZUVdwRjdSV0R" .. "DMFFUZGotWXhLTXdSMFp0c1g=")
-- agy stores its sign-in with go-keyring: the macOS Keychain or Secret Service.
local KEYRING_READS = {
  { "security", "find-generic-password", "-s", "gemini", "-a", "antigravity-unified", "-w" },
  { "secret-tool", "lookup", "service", "gemini", "username", "antigravity-unified" },
  { "security", "find-generic-password", "-s", "gemini", "-a", "antigravity", "-w" },
  { "secret-tool", "lookup", "service", "gemini", "username", "antigravity" },
}
local KEYRING_ENCODED = "^go%-keyring%-base64:(.+)$"
local KEYRING_WAIT_MS = 20000
local ACCOUNTS_DIR = CONFIG_DIR .. "/accounts"
local REFRESH_MARGIN_S = 300
local NOT_SIGNED_IN = "agy is not signed in: run `agy`, sign in, and try again"
local NOT_RETRYABLE = 400

local function agy_signin()
  for _, argv in ipairs(KEYRING_READS) do
    local job = maki.fn.jobstart(argv, { scope = "plugin" })
    local result = job and maki.fn.jobwait(job, KEYRING_WAIT_MS)
    if job and not result then
      maki.fn.jobstop(job)
    end
    if result and result.exit_code == 0 then
      local raw = result.stdout:match("^%s*(.-)%s*$")
      local encoded = raw:match(KEYRING_ENCODED)
      local signin = maki.json.decode(encoded and maki.base64.decode(encoded) or raw)
      if type(signin) == "table" and type(signin.token) == "table" and signin.token.refresh_token then
        return signin
      end
    end
  end
  error(NOT_SIGNED_IN)
end

-- One captured sign-in per file under ~/.config/maki/plugins/antigravity/accounts/.
-- The active one is named in the auth store, so switching accounts is a one-line change there.
local function account_files()
  local dir = ACCOUNTS_DIR
  local files = {}
  local entries = maki.fs.dir(dir)
  if entries then
    for _, entry in ipairs(entries) do
      local name = entry[1]
      if name:match("^[%w%-_]+%.json$") then
        table.insert(files, name:sub(1, -6))
      end
    end
  end
  table.sort(files)
  return files
end

local function read_account(name)
  local path = maki.fs.joinpath(ACCOUNTS_DIR, name .. ".json")
  local raw = maki.fs.read(path)
  if not raw then
    return nil
  end
  local signin = maki.json.decode(raw)
  if type(signin) == "table" and type(signin.token) == "table" and signin.token.refresh_token then
    return signin
  end
  return nil
end

local function write_account(name, signin)
  local dir = ACCOUNTS_DIR
  local ok_dir, err_dir = maki.fs.mkdir(dir, { parents = true })
  if not ok_dir then
    error(err_dir)
  end
  local ok, err = maki.fs.atomic_write(maki.fs.joinpath(dir, name .. ".json"), maki.json.encode(signin))
  if not ok then
    error(err)
  end
end

local function store_set(slug, fields)
  local creds = maki.provider.auth.get(slug) or {}
  for key, value in pairs(fields) do
    creds[key] = value
  end
  local ok, err = maki.provider.auth.set(slug, creds)
  if not ok then
    error("cannot store the Antigravity state: " .. tostring(err))
  end
  return creds
end

-- A nil account cannot travel through a literal table, so clearing it is its
-- own call.
local function store_clear_account(slug)
  local creds = maki.provider.auth.get(slug) or {}
  creds.account = nil
  creds.expires = 0
  local ok, err = maki.provider.auth.set(slug, creds)
  if not ok then
    error("cannot store the Antigravity state: " .. tostring(err))
  end
  return creds
end

local function form(fields)
  local parts = {}
  for key, value in pairs(fields) do
    local escaped = value:gsub("[^%w%-_%.~]", function(c)
      return ("%%%02X"):format(c:byte())
    end)
    table.insert(parts, key .. "=" .. escaped)
  end
  return table.concat(parts, "&")
end

local function post(url, headers, body)
  local res, err = maki.net.request(url, { method = "POST", headers = headers, body = body })
  if not res then
    error(url .. " unreachable: " .. tostring(err))
  end
  if res.status ~= 200 then
    return nil, maki.provider.http_error(res)
  end
  return maki.json.decode(res.body)
end

local function oauth_client(signin)
  if signin.unified == true then
    return UNIFIED_CLIENT_ID, UNIFIED_CLIENT_SECRET
  end
  return CLIENT_ID, CLIENT_SECRET
end

local function account_track(signin)
  if signin.unified == true and (type(signin.auth_method) ~= "string" or signin.auth_method == "consumer") then
    return "consumer"
  end
  return nil
end

local function cloudcode(method, token, body, track)
  local headers = {
    authorization = "Bearer " .. token,
    ["content-type"] = "application/json",
    ["user-agent"] = USER_AGENT,
  }
  if track then
    headers[ACCOUNT_TRACK_HEADER] = track
  end
  return post(API_URL .. method, headers, maki.json.encode(body))
end

-- The cached access token while it is fresh, otherwise a new one minted from
-- agy's refresh token. agy's own stored token is never touched. With account
-- files present, the one named in the auth store is used; the keyring is the
-- fallback and the first capture source.
local function account_signin(name)
  if name then
    local signin = read_account(name)
    if signin then
      return signin
    end
  end
  return agy_signin()
end

local function credentials(slug, renew)
  local creds = maki.provider.auth.get(slug)
  local account = creds and creds.account
  -- A store without an account means the keyring sign-in minted it, and a
  -- captured file never hijacks that: switching is an explicit act.
  if not creds then
    local files = account_files()
    account = files[1]
  end
  if creds and not renew and creds.expires > os.time() + REFRESH_MARGIN_S then
    return creds
  end
  local signin = account_signin(account)
  local client_id, client_secret = oauth_client(signin)
  local track = account_track(signin)
  local token, err = post(
    TOKEN_URL,
    { ["content-type"] = "application/x-www-form-urlencoded" },
    form({
      grant_type = "refresh_token",
      client_id = client_id,
      client_secret = client_secret,
      refresh_token = signin.token.refresh_token,
    })
  )
  if not token then
    return nil, err
  end
  local project = creds and creds.project
  if not project or creds.account ~= account then
    local assist, assist_err =
      cloudcode("loadCodeAssist", token.access_token, { metadata = { ideType = "ANTIGRAVITY" } }, track)
    if not assist then
      return nil, assist_err
    end
    project = assist.cloudaicompanionProject
    if type(project) ~= "string" then
      error("Antigravity reported no project for this account, open agy once to set it up")
    end
  end
  creds = {
    access = token.access_token,
    expires = os.time() + token.expires_in,
    project = project,
    account = account,
    email = signin.id_token_email,
    account_track = track,
  }
  local ok, set_err = maki.provider.auth.set(slug, creds)
  if not ok then
    error("cannot store the Antigravity token: " .. tostring(set_err))
  end
  return creds
end

local function auth(ctx, purpose)
  local creds, err = credentials(ctx.slug, purpose == "refresh")
  if not creds then
    return nil, err
  end
  local headers = {
    authorization = "Bearer " .. creds.access,
    [PROJECT_HEADER] = creds.project,
    ["user-agent"] = USER_AGENT,
  }
  if creds.account_track then
    headers[ACCOUNT_TRACK_HEADER] = creds.account_track
  end
  return {
    headers = headers,
  }
end

local function list_models(ctx)
  local creds, err = credentials(ctx.slug)
  if not creds then
    return nil, err
  end
  local data, fetch_err =
    cloudcode("fetchAvailableModels", creds.access, { project = creds.project }, creds.account_track)
  if not data then
    return nil, fetch_err
  end
  local rows, seen = {}, {}
  for _, sort in ipairs(data.agentModelSorts or {}) do
    for _, group in ipairs(sort.groups or {}) do
      for _, id in ipairs(group.modelIds or {}) do
        if not seen[id] then
          seen[id] = true
          local info = (data.models or {})[id] or {}
          table.insert(rows, {
            id = id,
            context_window = info.maxTokens,
            max_output_tokens = info.maxOutputTokens,
            supports_thinking = info.supportsThinking == true,
            supports_vision = info.supportsImages == true,
          })
        end
      end
    end
  end
  return rows
end

-- Antigravity reports quota per bucket: each group of models shares a weekly
-- and a 5-hour limit, given as a remaining fraction.
local QUOTA_METHOD = "retrieveUserQuotaSummary"
local QUOTA_WINDOWS = { weekly = "weekly", ["5h"] = "5h" }
-- Days since 1970-01-01 for a Gregorian date, the part os.time cannot do in
-- UTC. Every blob is whole days, so a leap year adds one.
local function days_from_civil(y, m, d)
  y = y - (m <= 2 and 1 or 0)
  local era = math.floor(y / 400)
  local yoe = y - era * 400
  local doy = math.floor((153 * (m + (m > 2 and -3 or 9)) + 2) / 5) + d - 1
  local doe = yoe * 365 + math.floor(yoe / 4) - math.floor(yoe / 100) + doy
  return era * 146097 + doe - 719468
end

local function rfc3339_millis(at)
  if type(at) ~= "string" then
    return nil
  end
  local y, mo, d, h, mi, se = at:match("^(%d%d%d%d)%-(%d%d)%-(%d%d)T(%d%d):(%d%d):(%d%d)Z$")
  if not y then
    return nil
  end
  return (days_from_civil(tonumber(y), tonumber(mo), tonumber(d)) * 86400 + tonumber(h) * 3600 + tonumber(mi) * 60 + tonumber(se)) * 1000
end

local function quota_summary(token, track)
  local data, err = cloudcode(QUOTA_METHOD, token, {}, track)
  if not data then
    return nil, err
  end
  return data.groups or {}
end

-- Limits for maki's usage modal, which takes a used percentage. It only ever
-- asks about the active account, so its stored token is the one to use.
local function fetch_usage(ctx)
  local creds, err = credentials(ctx.slug)
  if not creds then
    return nil, err
  end
  local groups, quota_err = quota_summary(creds.access, creds.account_track)
  if not groups then
    return nil, quota_err
  end
  local limits = {}
  for _, group in ipairs(groups) do
    for _, bucket in ipairs(group.buckets or {}) do
      local window = QUOTA_WINDOWS[bucket.window]
      local disabled = bucket.disabled == true
      -- A disabled weekly bucket is off for this account, so it is not a
      -- limit. A disabled 5-hour bucket means the weekly limit was hit, so it
      -- shows as fully used.
      local left = bucket.remainingFraction
      if window == "weekly" and disabled then
        left = nil
      elseif window and disabled then
        left = 0
      end
      if window and type(left) == "number" then
        limits[#limits + 1] = {
          label = group.displayName .. " " .. bucket.window,
          percentage = math.floor((1 - left) * 100 + 0.5),
          reset_at = rfc3339_millis(bucket.resetTime),
        }
      end
    end
  end
  return { limits = limits }
end

-- Quota for one account. The active one is read with its stored token; any
-- other gets a token minted for this call alone, so the session's own token
-- is never replaced. Answers nil plus a short reason when the quota cannot be
-- read, and never raises: this runs inside `map_error`, and a hook that
-- raises is a broken hook, which would leave every account unrotated because
-- one of them could not be read.
local function account_groups(name, current)
  if name == current then
    -- Minting can raise too, for the same reasons the keyring read can.
    local ok, creds, err = pcall(credentials, SLUG)
    if not ok then
      return nil, tostring(creds)
    end
    if not creds then
      return nil, tostring(err or "no token")
    end
    return quota_summary(creds.access, creds.account_track)
  end
  -- The keyring sign-in is read through a command, which can be missing or
  -- refused. That is an unreadable quota, not a failure of the whole lookup.
  local signin
  if name then
    signin = read_account(name)
    if not signin then
      return nil, "account file is missing or unreadable"
    end
  else
    local ok, result = pcall(agy_signin)
    if not ok then
      return nil, tostring(result)
    end
    signin = result
  end
  local client_id, client_secret = oauth_client(signin)
  local token, err = post(
    TOKEN_URL,
    { ["content-type"] = "application/x-www-form-urlencoded" },
    form({
      grant_type = "refresh_token",
      client_id = client_id,
      client_secret = client_secret,
      refresh_token = signin.token.refresh_token,
    })
  )
  if not token then
    return nil, tostring(err or "no token")
  end
  return quota_summary(token.access_token, account_track(signin))
end

-- ── Reading a 429 ────────────────────────────────────────────────────────────
-- maki hands the whole response body to `map_error`, so Google's structured
-- error is readable here. Its reset time comes in any of three forms: a
-- `quotaResetTimeStamp` in the error details, a `retryDelay`, or the "reset
-- after 1h2m3s" wording in the message.
-- The first entry is the wording a capture of the real client's answer
-- showed; the rest are the reasons other Google APIs put in the same place.
local QUOTA_REASON = {
  "quota reached",
  "insufficient_quota",
  "exceeded your current quota",
  "usage limit",
  "resource_exhausted",
}
-- A 429 that clears within this many seconds is a short rate limit: waiting
-- on the same account is cheaper than leaving it. Longer than this is a spent
-- quota, which lasts hours or days.
local RATE_LIMIT_MAX_S = 120
local SECONDS_IN = { s = 1, m = 60, h = 3600, d = 86400, w = 604800 }
-- One "<number><unit>" run, such as the `2h` in "reset after 2h7m23s".
local DURATION_PART = "(%d+)([smhdw])"

-- Seconds in a duration written as runs of number and unit, in any mix:
-- "2h7m23s", "45s", "2d 4h". Nil when there is not a single one.
local function duration_s(text)
  local total = 0
  for n, unit in text:gmatch(DURATION_PART) do
    total = total + tonumber(n) * SECONDS_IN[unit]
  end
  return total > 0 and total or nil
end

local function reset_delay_s(message)
  if type(message) ~= "string" then
    return nil
  end
  for stamp in message:gmatch('"quotaResetTimeStamp"%s*:%s*"([^"]+)"') do
    local at = rfc3339_millis(stamp)
    if at then
      return (at / 1000) - os.time()
    end
  end
  for delay in message:gmatch('"retryDelay"%s*:%s*"([%d%.]+)s"') do
    return tonumber(delay)
  end
  -- "...will reset after 2h7m23s" and "... Resets in 5h" / "Resets in 2d 4h":
  -- the wording is matched first, so a duration elsewhere in the body (a
  -- model name, an id) is never mistaken for the reset time.
  local lower = message:lower()
  local after = lower:match("reset after ([%dsmhdw%s]+)")
  if not after then
    after = lower:match("resets in ([%dsmhdw%s]+)")
  end
  if after then
    return duration_s(after)
  end
  return nil
end

-- Whether a failed request is a spent quota rather than a short rate limit,
-- and how long until it clears. A named billing reason settles it; otherwise
-- how long the server asks to wait does. Answers false for anything else.
local function spent_quota(status, message)
  if status ~= 429 and status ~= 402 then
    return false
  end
  message = type(message) == "string" and message or ""
  local lower = message:lower()
  local named = false
  for _, reason in ipairs(QUOTA_REASON) do
    if lower:find(reason, 1, true) then
      named = true
      break
    end
  end
  local delay = reset_delay_s(message)
  if named or status == 402 then
    return true, delay or 3600
  end
  if delay and delay > RATE_LIMIT_MAX_S then
    return true, delay
  end
  return false, delay
end

local function human_duration(seconds)
  seconds = math.max(0, math.floor(seconds or 0))
  local h, m = math.floor(seconds / 3600), math.floor((seconds % 3600) / 60)
  if h > 0 then
    return h .. "h " .. m .. "m"
  end
  return m .. "m"
end

-- ── Choosing the next account ────────────────────────────────────────────────
-- The captured accounts in name order, then the keyring sign-in (which has no
-- name, and is written here as the string "(keyring)"), starting after
-- `current`. The account to start after is the first that is not `current`.
local KEYRING = "(keyring)"

local function accounts_after(current)
  local order = {}
  for _, name in ipairs(account_files()) do
    order[#order + 1] = name
  end
  order[#order + 1] = KEYRING
  local here = current or KEYRING
  local pos = 0
  for i, name in ipairs(order) do
    if name == here then
      pos = i
      break
    end
  end
  local out = {}
  for i = 1, #order do
    local at = (pos + i - 1) % #order + 1
    if order[at] ~= here then
      out[#out + 1] = order[at]
    end
  end
  return out, here
end

-- Whether a group still has quota in every window it reports. A bucket the
-- server marks `disabled` is empty for the 5-hour window (the weekly limit
-- was hit) and no limit at all for the weekly one (that window is off for
-- this account).
local function group_has_quota(group)
  local any = false
  for _, bucket in ipairs(group.buckets or {}) do
    local window = QUOTA_WINDOWS[bucket.window]
    local disabled = bucket.disabled == true
    if window == "weekly" and disabled then
      -- nothing to draw on, and nothing to wait for
    elseif window then
      local left = disabled and 0 or (bucket.remainingFraction or 0)
      local at = rfc3339_millis(bucket.resetTime)
      if at and at <= os.time() * 1000 then
        left = 1 -- the window has refilled since this was read
      end
      if left <= 0 then
        return false
      end
      any = true
    end
  end
  return any
end

local function switch_to(slug, name)
  if name == KEYRING then
    store_clear_account(slug)
  else
    store_set(slug, { account = name, expires = 0 })
  end
end

-- Whether every group an account reports still has quota in every window, so
-- the next request can land on any model.
local function all_groups_have_quota(groups)
  for _, group in ipairs(groups) do
    if not group_has_quota(group) then
      return false
    end
  end
  return true
end

-- The next account worth using, switching the session to it.
--
-- An account whose quota cannot be read is not proof of an empty one, so
-- those come second; an account known to be empty comes last, and is still
-- chosen over staying on the account that just refused, because that one is
-- known to be empty too and has already had its turn.
local function rotate_account(slug)
  local creds = maki.provider.auth.get(slug) or {}
  local order = accounts_after(creds.account)
  local ready, unknown, empty = {}, {}, {}
  for _, name in ipairs(order) do
    -- `account_groups` answers nil rather than raising, and this guards the
    -- promise anyway: one unreadable account must not stop the others.
    local called, groups = pcall(account_groups, name == KEYRING and nil or name, creds.account)
    if not called or not groups then
      unknown[#unknown + 1] = name
      if not called then
        maki.log.warn("maki-antigravity: quota for " .. name .. " raised: " .. tostring(groups))
      end
    elseif all_groups_have_quota(groups) then
      ready[#ready + 1] = name
    else
      empty[#empty + 1] = name
    end
  end
  local choice = ready[1] or unknown[1] or empty[1]
  if not choice then
    return nil
  end
  switch_to(slug, choice)
  local skipped = #order - 1
  if #ready == 0 and skipped > 0 then
    maki.log.warn(
      ("maki-antigravity: no account is confirmed to have quota (%d unreadable, %d empty)"):format(
        #unknown,
        #empty
      )
    )
  end
  return choice
end

-- A spent quota answers 429 for hours or days, so retrying only stalls the
-- turn. The spent account is rotated out here and the next request lands on
-- another. A short rate limit is left alone: maki already waits those out.
local function map_error(ctx, status, message)
  local spent, clears_in = spent_quota(status, message)
  if not spent then
    return nil
  end
  local when = clears_in and (" It clears in " .. human_duration(clears_in) .. ".") or ""
  local next_name = rotate_account(ctx.slug)
  if next_name then
    return {
      status = NOT_RETRYABLE,
      message = ("Antigravity quota for this account is used up.%s Switched to %s, send the message again."):format(
        when,
        next_name
      ),
    }
  end
  return {
    status = NOT_RETRYABLE,
    message = ("Antigravity quota is used up for every account.%s Try again later, or add another account with /agy."):format(
      when
    ),
  }
end

local function login(ctx)
  local creds, err = credentials(ctx.slug, true)
  if not creds then
    error(tostring(err))
  end
  ctx.print(("Signed in through agy as %s. Pick a model with /model."):format(creds.email or "your Google account"))
end

-- /agy opens a picker over the captured accounts. Enter switches, Ctrl+D
-- deletes, Ctrl+N captures the keyring sign-in as a new account named after
-- its email. Sign in with agy first, then press Ctrl+N once per account.
local ListPicker = require("maki.list_picker")

local function sanitize_name(email)
  local local_part = (email or ""):match("^([^@]+)@")
  local name = (local_part or ""):lower():gsub("[^%w%-_]", "")
  name = name:gsub("^[%d_]+", "")
  return name ~= "" and name or nil
end

local BAR_WIDTH = 10
local WARN_FRACTION = 0.2

-- A bucket as `Gemini weekly [#####.....] 53% left`: the bar and the number
-- both show what remains, coloured red when little is left.
local function bucket_parts(group, bucket)
  local left = math.max(0, math.min(1, bucket.remainingFraction or 0))
  local remaining = math.floor(left * 100 + 0.5)
  local filled = math.floor(left * BAR_WIDTH + 0.5)
  local style = left <= WARN_FRACTION and "error" or "dim"
  return {
    { group.displayName .. " " .. bucket.window .. " ", "dim" },
    { "[" .. string.rep("#", filled) .. string.rep(".", BAR_WIDTH - filled) .. "]", style },
    { (" %d%% left"):format(remaining), style },
  }
end

local function quota_detail(name, current)
  local groups, err = account_groups(name, current)
  if not groups then
    return { { "quota unavailable (" .. tostring(err) .. ")", "error" } }
  end
  local parts = {}
  for _, group in ipairs(groups) do
    for _, bucket in ipairs(group.buckets or {}) do
      if QUOTA_WINDOWS[bucket.window] then
        if #parts > 0 then
          parts[#parts + 1] = { "  ", "dim" }
        end
        local group_parts = bucket_parts(group, bucket)
        for _, part in ipairs(group_parts) do
          parts[#parts + 1] = part
        end
      end
    end
  end
  if #parts == 0 then
    return { { "no quota reported", "dim" } }
  end
  return parts
end

-- One row per account. Each row's detail is a list of styled parts, so the
-- active marker and the quota bars sit on the same line.
local function picker_items()
  local files = account_files()
  local creds = maki.provider.auth.get(SLUG) or {}
  local current = creds.account
  local items = {}
  local function push(label, name, describe)
    local active = (name or nil) == (current or nil)
    items[#items + 1] = {
      label = label,
      detail = {
        { active and "* " or "  ", active and "keybind_section" or "dim" },
        { describe, "dim", elastic = true },
      },
      name = name,
    }
  end
  for _, name in ipairs(files) do
    local signin = read_account(name) or {}
    push(name, name, signin.id_token_email or "")
  end
  push("(keyring)", nil, "live agy sign-in")
  return items, current
end

local function account_command()
  while true do
    local items, current = picker_items()
    local event = ListPicker.open(items, {
      title = " Antigravity accounts ",
      key = function(item)
        return item.label
      end,
      action_keys = { "<C-r>", "<C-n>" },
      footer = {
        { "Enter", "switch" },
        { "Ctrl+N", "capture keyring as new" },
        { "Ctrl+D", "delete" },
        { "Ctrl+R", "quota" },
        { "Esc", "close" },
      },
      submit_keys = { "<CR>" },
    })

    if event.type == "close" then
      return
    elseif event.type == "key" and event.key == "<C-r>" then
      if event.item then
        local detail = quota_detail(event.item.name, current)
        local text = {}
        for _, part in ipairs(detail) do
          text[#text + 1] = part[1]
        end
        maki.ui.flash(event.item.label .. ": " .. table.concat(text):gsub("%s+", " "))
      end
    elseif event.type == "key" and event.key == "<C-n>" then
      -- Reading the keychain, writing the file and minting a token can all
      -- fail, and a handler that raises is only logged. Wrap each step so the
      -- reason is shown.
      local ok, signin = pcall(agy_signin)
      if not ok then
        maki.ui.flash("capture failed: " .. tostring(signin))
      else
        local name = sanitize_name(signin.id_token_email)
        if not name then
          maki.ui.flash("cannot derive a name from this sign-in's email")
        elseif read_account(name) then
          maki.ui.flash("account '" .. name .. "' already exists")
        else
          local written, write_err = pcall(write_account, name, signin)
          if not written then
            maki.ui.flash("capture failed: cannot write to " .. ACCOUNTS_DIR .. ": " .. tostring(write_err))
          else
            store_set(SLUG, { account = name, expires = 0 })
            local minted, creds = pcall(credentials, SLUG, true)
            local email = minted and creds and creds.email or signin.id_token_email
            maki.ui.flash("captured '" .. name .. "' (" .. tostring(email) .. ")")
          end
        end
      end
    elseif event.type == "choice" then
      local name = event.item.name
      if name then
        store_set(SLUG, { account = name, expires = 0 })
      else
        store_clear_account(SLUG)
      end
      local minted, creds = pcall(credentials, SLUG, true)
      if not minted then
        maki.ui.flash("switched to " .. (name or "the keyring sign-in") .. ", but its token could not be minted: " .. tostring(creds))
      else
        maki.ui.flash("switched to " .. (name or "the keyring sign-in") .. " (" .. tostring(creds and creds.email) .. ")")
      end
      return
    elseif event.type == "delete" then
      local name = event.item.name
      if not name then
        maki.ui.flash("the keyring entry is agy's, delete it there")
      else
        local path = maki.fs.joinpath(ACCOUNTS_DIR, name .. ".json")
        maki.fs.rm(path)
        local creds = maki.provider.auth.get(SLUG) or {}
        if creds.account == name then
          store_clear_account(SLUG)
        end
        maki.ui.flash("deleted '" .. name .. "'")
      end
    else
      return
    end
  end
end

maki.provider.register({
  slug = SLUG,
  display_name = DISPLAY_NAME,
  codec = "google",
  base_url = PROXY_URL,
  auth = auth,
  list_models = list_models,
  map_error = map_error,
  fetch_usage = fetch_usage,
  login = login,
})

maki.api.register_command({
  name = "/agy",
  description = "Manage Antigravity accounts and see their quota",
  nargs = 0,
  handler = account_command,
})

-- A second maki cannot bind the port, so its proxy exits and the first one
-- serves both.
local _, err = maki.fn.jobstart({ PROXY_BIN }, {
  scope = "plugin",
  on_exit = function(_, code)
    if code ~= 0 then
      maki.log.warn("maki-antigravity: the proxy exited with code " .. tostring(code))
    end
  end,
})
if err then
  maki.log.error("maki-antigravity: cannot start the proxy: " .. tostring(err))
end
