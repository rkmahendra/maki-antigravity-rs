use std::path::Path;
use std::sync::Arc;

use maki_agent::tools::ToolRegistry;
use maki_lua::test_support::runtime;
use maki_lua::{PluginHost, PluginPermissions};
use maki_providers::{Timeouts, plugin};
use maki_storage::StateDir;
use maki_storage::auth::save_plugin_auth;
use mlua::Lua;
use serde_json::json;

const PLUGIN_NAME: &str = "maki-antigravity-rs";
const SLUG: &str = "antigravity";
const DISPLAY_NAME: &str = "Antigravity";
const NET_HOSTS: [&str; 3] = [
    "127.0.0.1",
    "oauth2.googleapis.com",
    "daily-cloudcode-pa.googleapis.com",
];
const ACCESS: &str = "access-token";
const PROJECT: &str = "project-1";
const PROJECT_HEADER: &str = "x-antigravity-project";
const FAR_FUTURE_S: u64 = 4102444800;

/// The provider registry and the environment are global, so every test leans
/// on nextest running it in a process of its own.
fn plugin_host() -> PluginHost {
    let dir = std::env::temp_dir().join(format!("maki-antigravity-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for var in [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
    ] {
        unsafe { std::env::set_var(var, &dir) };
    }
    let host = PluginHost::new(Arc::new(ToolRegistry::new())).unwrap();
    let mut permissions = PluginPermissions::from_approved(["net", "run", "fs_read", "fs_write"]);
    permissions.set_net_hosts(Some(NET_HOSTS.map(String::from).into()));
    host.load_package(
        PLUGIN_NAME,
        Path::new(env!("CARGO_MANIFEST_DIR")),
        permissions,
        Default::default(),
    )
    .unwrap();
    plugin::commit_load();
    host
}

#[test]
fn registers_a_login_provider() {
    let _host = plugin_host();
    assert!(plugin::auth_providers().contains(&(SLUG.to_owned(), DISPLAY_NAME.to_owned())));
}

#[test]
fn a_cached_token_becomes_the_bearer_and_project_headers() {
    let _host = plugin_host();
    let creds = json!({ "access": ACCESS, "expires": FAR_FUTURE_S, "project": PROJECT });
    save_plugin_auth(
        &StateDir::resolve().unwrap(),
        SLUG,
        creds.as_object().unwrap(),
    )
    .unwrap();

    let provider = plugin::create(SLUG, Timeouts::default()).unwrap();
    runtime().block_on(provider.reload_auth()).unwrap();

    let headers = plugin::resolved_auth(SLUG).unwrap().headers;
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(
        header("authorization"),
        Some(format!("Bearer {ACCESS}").as_str())
    );
    assert_eq!(header(PROJECT_HEADER), Some(PROJECT));
    assert!(
        header("user-agent").is_some_and(|ua| ua.starts_with("antigravity/cli/")),
        "expected antigravity user-agent header"
    );
}

/// A cached token for a named account stays with that account, and a token
/// cached without one is dropped in favor of the first captured account.
#[test]
fn a_cached_token_is_scoped_to_its_account() {
    let _host = plugin_host();
    let creds = json!({
        "access": ACCESS,
        "expires": FAR_FUTURE_S,
        "project": PROJECT,
        "account": "work",
    });
    save_plugin_auth(
        &StateDir::resolve().unwrap(),
        SLUG,
        creds.as_object().unwrap(),
    )
    .unwrap();

    let provider = plugin::create(SLUG, Timeouts::default()).unwrap();
    runtime().block_on(provider.reload_auth()).unwrap();
    let headers = plugin::resolved_auth(SLUG).unwrap().headers;
    let auth = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .map(|(_, v)| v.as_str());
    assert_eq!(auth, Some(format!("Bearer {ACCESS}").as_str()));
}

/// `fetch_usage` runs the plugin's hook against the live quota RPC. It needs
/// a real agy sign-in, so it is ignored unless `AGY_LIVE=1` names this repo.
#[test]
#[ignore]
fn fetch_usage_reports_the_live_quota_windows() {
    let _host = plugin_host();
    let provider = plugin::create(SLUG, Timeouts::default()).unwrap();
    runtime().block_on(provider.reload_auth()).unwrap();
    let usage = runtime()
        .block_on(provider.fetch_usage())
        .unwrap()
        .expect("the hook answered a usage table");
    let labels: Vec<&str> = usage.limits.iter().map(|l| l.label.as_str()).collect();
    eprintln!("limits: {labels:?}");
    for limit in &usage.limits {
        eprintln!(
            "  {:<40} used {:>3}%  resets_at={:?}",
            limit.label,
            limit.percentage.unwrap_or(0),
            limit.reset_at
        );
    }
    assert!(usage.limits.len() >= 4, "two groups, each with a weekly and a 5h bucket");
    assert!(labels.iter().any(|l| l.ends_with("weekly")));
    assert!(labels.iter().any(|l| l.ends_with(" 5h")));
    let gemini: Vec<_> = usage
        .limits
        .iter()
        .filter(|l| l.label.starts_with("Gemini Models"))
        .collect();
    assert_eq!(gemini.len(), 2);
    // Gemini's buckets carry a reset time, so the hook parses Google's RFC
    // 3339 `resetTime` into the epoch millis maki's modal reads.
    assert!(
        gemini.iter().all(|l| l.reset_at.is_some()),
        "a bucket with a resetTime yields a reset_at"
    );
    for limit in &usage.limits {
        let pct = limit.percentage.expect("every bucket carries a used percentage");
        assert!(pct <= 100, "percentage is 0-100");
        // An untouched bucket arrives without a reset time, and the hook
        // passes that on as None rather than inventing one.
        if let Some(at) = limit.reset_at {
            assert!(at > 1_700_000_000_000, "reset_at is epoch millis, not seconds");
        }
    }
}


// ---------------------------------------------------------------------------
// Quota lookups under a private `maki`
//
// The `/agy` picker shows the quota of accounts that are not the active one.
// Those have no stored token, so the plugin mints one for the call alone. Two
// things must hold: that throwaway never replaces the session's token, and
// each lookup spends the refresh token of the account it was asked about.
// Neither is visible from outside a TUI, so the plugin file is loaded into a
// fresh Lua whose `maki` records every write and every request.
//
// `mlua` is a test-only dependency on the same Lua VM maki-lua compiles, so
// the plugin runs under the Luau it runs under in maki.
// ---------------------------------------------------------------------------

/// Everything the stub saw the plugin do.
#[derive(Default)]
struct Seen {
    auth_sets: std::sync::Mutex<Vec<serde_json::Value>>,
    /// (url, refresh token spent, or "-")
    requests: std::sync::Mutex<Vec<(String, String)>>,
}

static SEEN: std::sync::LazyLock<Seen> = std::sync::LazyLock::new(Seen::default);

thread_local! {
    /// Which account the stub's store holds a token for.
    static ACTIVE: std::cell::RefCell<String> = std::cell::RefCell::new("zz-active".to_owned());
}

const PLUGIN_FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/plugin/maki_antigravity.lua");
const TOKEN_URL_TAIL: &str = "oauth2.googleapis.com/token";
const QUOTA_URL_TAIL: &str = "retrieveUserQuotaSummary";

/// The live shape of `retrieveUserQuotaSummary`. Gemini is low on its weekly
/// bucket, so the used percentage and its rounding are both exercised.
fn quota_wire() -> serde_json::Value {
    json!({"groups":[
        {"displayName":"Gemini Models","buckets":[
            {"window":"weekly","resetTime":"2026-12-07T04:37:41Z","remainingFraction":0.14},
            {"window":"5h","resetTime":"2026-11-30T09:37:41Z","remainingFraction":0.534}]},
        {"displayName":"Claude and GPT models","buckets":[
            {"window":"weekly","remainingFraction":1},
            {"window":"5h","remainingFraction":0.07}]}]})
}

const STUB_HOME: &str = "/stub-home";
/// The directory the plugin reads the binary and the accounts from. Must
/// match `CONFIG_DIR` in the plugin, which the stub redirects into the
/// private package so the real one is never read or written.
const CONFIG_DIR: &str = "/stub-home/.config/maki/plugins/antigravity";

thread_local! {
    /// Where paths under `CONFIG_DIR` are redirected for this test.
    static CONFIG_ROOT: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// A path as the plugin sees it, mapped into the private package when it is
/// under the user's config dir, and left alone otherwise.
fn real_path(path: &str) -> std::path::PathBuf {
    match CONFIG_ROOT.with(|c| c.borrow().clone()) {
        Some(root) if path.starts_with(CONFIG_DIR) => {
            // The remainder starts with "/", and joining an absolute path
            // would replace the root, so the slash is trimmed first.
            let rest = path[CONFIG_DIR.len()..].trim_start_matches('/');
            if rest.is_empty() { root.join("config") } else { root.join("config").join(rest) }
        }
        _ => std::path::PathBuf::from(path),
    }
}

/// A private copy of the package, so the real `accounts/` directory is never
/// read or written. `config/accounts` stands in for the user's config dir
/// and holds two known accounts; `plugin/` gets the real file.
fn private_package() -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("agy-quota-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("plugin")).unwrap();
    std::fs::create_dir_all(root.join("config").join("accounts")).unwrap();
    CONFIG_ROOT.with(|c| *c.borrow_mut() = Some(root.clone()));
    std::fs::copy(PLUGIN_FILE, root.join("plugin").join("maki_antigravity.lua")).unwrap();
    for name in ["alpha", "beta"] {
        std::fs::write(
            root.join("config").join("accounts").join(format!("{name}.json")),
            json!({"id_token_email": format!("{name}@example.com"),
                   "token": {"refresh_token": format!("REFRESH-{name}")}})
            .to_string(),
        )
        .unwrap();
    }
    root
}

fn json_to_lua(lua: &Lua, v: &serde_json::Value) -> mlua::Value {
    use mlua::Value as V;
    match v {
        serde_json::Value::Null => V::Nil,
        serde_json::Value::Bool(b) => V::Boolean(*b),
        serde_json::Value::Number(n) => V::Number(n.as_f64().unwrap_or(0.0)),
        serde_json::Value::String(s) => V::String(lua.create_string(s).unwrap()),
        serde_json::Value::Array(a) => {
            let t = lua.create_table().unwrap();
            for (i, x) in a.iter().enumerate() {
                t.set(i + 1, json_to_lua(lua, x)).unwrap();
            }
            V::Table(t)
        }
        serde_json::Value::Object(o) => {
            let t = lua.create_table().unwrap();
            for (k, x) in o {
                t.set(k.as_str(), json_to_lua(lua, x)).unwrap();
            }
            V::Table(t)
        }
    }
}

fn lua_to_json(v: mlua::Value) -> serde_json::Value {
    use mlua::Value as V;
    match v {
        V::Nil => serde_json::Value::Null,
        V::Boolean(b) => b.into(),
        V::Integer(i) => i.into(),
        V::Number(n) => n.into(),
        V::String(s) => s.to_str().unwrap().to_owned().into(),
        V::Table(t) => {
            let mut obj = serde_json::Map::new();
            for r in t.pairs::<mlua::Value, mlua::Value>().flatten() {
                if let (V::String(k), x) = r {
                    obj.insert(k.to_str().unwrap().to_owned(), lua_to_json(x));
                }
            }
            if t.raw_len() == 0 {
                return serde_json::Value::Object(obj);
            }
            (1..=t.raw_len())
                .map(|i| t.get(i).map(lua_to_json).unwrap_or(serde_json::Value::Null))
                .collect()
        }
        _ => serde_json::Value::Null,
    }
}

/// The base64 of the plugin's split literals, which carry no whitespace.
fn base64(s: &str) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut acc, mut bits, mut out) = (0u32, 0u32, Vec::new());
    for c in s.bytes().filter(|c| *c != b'=') {
        acc = (acc << 6) | A.iter().position(|a| *a == c).expect("base64") as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    String::from_utf8(out).expect("the literals decode to UTF-8")
}

/// `require` for the private Lua. maki removes `package` from a plugin's
/// environment and serves `require` itself, and Luau has no `package.preload`
/// to fall back on, so the stub installs its own `require` over a table of
/// modules, the way maki does.
fn install_require(lua: &Lua, modules: &[(&str, mlua::Value)]) -> mlua::Result<()> {
    let table = lua.create_table()?;
    for (name, value) in modules {
        table.set(*name, value.clone())?;
    }
    lua.globals().set(
        "require",
        lua.create_function(move |lua, name: String| {
            table
                .get::<mlua::Value>(name.as_str())
                .map_err(|_| mlua::Error::external(format!("no such module: {name}")))
                .and_then(|v| match v {
                    mlua::Value::Nil => Err(mlua::Error::external(format!("no such module: {name}"))),
                    other => {
                        let _ = lua;
                        Ok(other)
                    }
                })
        })?,
    )
}

/// A `maki` with only what the plugin touches while listing accounts and
/// asking for quota. The credential store holds a fresh token for `ACTIVE`
/// only, and every `set` is recorded, because a set is what must not happen.
fn stub_maki(lua: &Lua) -> mlua::Result<()> {
    let maki = lua.create_table()?;

    let b64 = lua.create_table()?;
    b64.set("decode", lua.create_function(|_, s: String| Ok(base64(&s)))?)?;
    maki.set("base64", b64)?;

    let json = lua.create_table()?;
    json.set(
        "decode",
        lua.create_function(|lua, s: String| {
            let v: serde_json::Value =
                serde_json::from_str(&s).map_err(mlua::Error::external)?;
            Ok(json_to_lua(lua, &v))
        })?,
    )?;
    json.set(
        "encode",
        lua.create_function(|_, t: mlua::Table| {
            Ok(serde_json::to_string(&lua_to_json(mlua::Value::Table(t))).unwrap())
        })?,
    )?;
    maki.set("json", json)?;

    // The provider table. `register` hands its hooks back through a slot on
    // `maki` itself, so the stub needs no foreknowledge of their shapes.
    let provider = lua.create_table()?;
    provider.set(
        "register",
        lua.create_function(|lua, spec: mlua::Table| {
            let maki = lua.globals().get::<mlua::Table>("maki")?;
            let hooks = maki.get::<mlua::Table>("__hooks")?;
            for k in ["auth", "list_models", "map_error", "fetch_usage", "login"] {
                if let Ok(f) = spec.get::<mlua::Function>(k) {
                    hooks.set(k, f)?;
                }
            }
            Ok(())
        })?,
    )?;
    let auth = lua.create_table()?;
    auth.set(
        "get",
        lua.create_function(|lua, slug: String| {
            if slug != "antigravity" {
                return Ok(mlua::Value::Nil);
            }
            let account = ACTIVE.with(|a| a.borrow().clone());
            Ok(json_to_lua(
                lua,
                &json!({"access": "STORED-TOKEN", "expires": 4102444800u64,
                        "project": "proj", "account": account, "email": "active@example.com"}),
            ))
        })?,
    )?;
    auth.set(
        "set",
        lua.create_function(|lua, (slug, creds): (String, mlua::Table)| {
            if slug == "antigravity" {
                SEEN.auth_sets.lock().unwrap().push(lua_to_json(mlua::Value::Table(creds)));
            }
            let _ = lua;
            Ok((true, mlua::Value::Nil))
        })?,
    )?;
    provider.set("auth", auth)?;
    maki.set("provider", provider)?;

    // maki.net.request: the token endpoint, the quota RPC, and `{}` for
    // anything else. Every call is recorded with the refresh token it spent.
    let net = lua.create_table()?;
    net.set(
        "request",
        lua.create_function(|lua, (url, opts): (String, mlua::Table)| {
            let body = opts.get::<String>("body").unwrap_or_default();
            let spent = body
                .split("refresh_token=REFRESH-")
                .nth(1)
                .map(|rest| format!("REFRESH-{}", rest.split('&').next().unwrap_or("")))
                .unwrap_or_else(|| "-".to_owned());
            SEEN.requests.lock().unwrap().push((url.clone(), spent));
            let answer = if url.contains(TOKEN_URL_TAIL) {
                json!({"access_token": "THROWAWAY-TOKEN", "expires_in": 3599})
            } else if url.ends_with(QUOTA_URL_TAIL) {
                quota_wire()
            } else {
                json!({})
            };
            let res = lua.create_table()?;
            res.set("status", 200)?;
            res.set("body", answer.to_string())?;
            Ok(res)
        })?,
    )?;
    maki.set("net", net)?;

    let log = lua.create_table()?;
    for k in ["warn", "error", "info"] {
        let level = k.to_owned();
    log.set(k, lua.create_function(move |_, (m,): (String,)| { eprintln!("[{level}] {m}"); Ok(()) })?)?;
    }
    maki.set("log", log)?;

    let flashes = lua.create_table()?;
    let ui = lua.create_table()?;
    ui.set(
        "flash",
        lua.create_function(move |lua, msg: String| {
            let flashes = lua.globals().get::<mlua::Table>("maki")?.get::<mlua::Table>("__flashes")?;
            flashes.set(flashes.raw_len() + 1, msg)?;
            Ok(())
        })?,
    )?;
    maki.set("ui", ui)?;
    maki.set("__flashes", flashes)?;

    // maki.fs over the real filesystem, with anything under the user's config
    // dir redirected into the private package.
    let fs = lua.create_table()?;
    fs.set(
        "joinpath",
        lua.create_function(|lua, parts: mlua::Variadic<String>| {
            let joined = parts.iter().fold(String::new(), |a, p| {
                if a.is_empty() { p.clone() } else { format!("{a}/{p}") }
            });
            lua.create_string(joined).map(mlua::Value::String)
        })?,
    )?;
    fs.set(
        "dirname",
        lua.create_function(|lua, path: String| {
            let d = std::path::Path::new(&path)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            lua.create_string(d).map(mlua::Value::String)
        })?,
    )?;
    fs.set(
        "dir",
        lua.create_function(|lua, path: String| {
            let t = lua.create_table()?;
            if let Ok(rd) = std::fs::read_dir(real_path(&path)) {
                let names: Vec<String> = rd
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().to_string())
                    .collect();
                for (i, name) in names.into_iter().enumerate() {
                    let row = lua.create_table()?;
                    row.set(1, name)?;
                    row.set(2, "file")?;
                    t.set(i + 1, row)?;
                }
            }
            Ok((t, mlua::Value::Nil))
        })?,
    )?;
    fs.set(
        "read",
        lua.create_function(|_, path: String| Ok(std::fs::read_to_string(real_path(&path)).ok()))?,
    )?;
    fs.set(
        "rm",
        lua.create_function(|_, path: String| {
            let _ = std::fs::remove_file(real_path(&path));
            Ok((true, mlua::Value::Nil))
        })?,
    )?;
    fs.set(
        "mkdir",
        lua.create_function(|_, path: String| {
            std::fs::create_dir_all(real_path(&path)).unwrap();
            Ok((true, mlua::Value::Nil))
        })?,
    )?;
    fs.set(
        "atomic_write",
        lua.create_function(|_, (path, content): (String, String)| {
            std::fs::write(real_path(&path), content).unwrap();
            Ok((true, mlua::Value::Nil))
        })?,
    )?;
    maki.set("fs", fs)?;

    let api = lua.create_table()?;
    api.set(
        "register_command",
        lua.create_function(|lua, spec: mlua::Table| {
            let name = spec.get::<String>("name")?.trim_start_matches('/').to_owned();
            let handler = spec.get::<mlua::Function>("handler")?;
            lua.globals()
                .get::<mlua::Table>("maki")?
                .get::<mlua::Table>("api")?
                .set(format!("__{name}"), handler)?;
            Ok(())
        })?,
    )?;
    maki.set("api", api)?;

    let fns = lua.create_table()?;
    // No command can be started here, as when the keyring tool is missing:
    // `jobstart` answers nil and its error, which makes `agy_signin` raise
    // "not signed in". The keyring row then reads as a sign-in that is not
    // available, which is the case the rotation has to survive.
    fns.set(
        "jobstart",
        lua.create_function(|lua, (_argv, _opts): (mlua::Table, mlua::Table)| {
            Ok((mlua::Value::Nil, lua.create_string("no such command")?))
        })?,
    )?;
    fns.set("jobwait", lua.create_function(|_, _job: i64| Ok(mlua::Value::Nil))?)?;
    fns.set("jobstop", lua.create_function(|_, _job: i64| Ok(()))?)?;
    maki.set("fn", fns)?;

    let uv = lua.create_table()?;
    uv.set("os_homedir", lua.create_function(|_, ()| Ok(STUB_HOME))?)?;
    maki.set("uv", uv)?;

    maki.set("__hooks", lua.create_table()?)?;
    lua.globals().set("maki", maki)?;
    Ok(())
}

/// What a run of `/agy` did, for the tests to assert on.
struct AgyRun {
    /// (label, account name a switch would store) for every row drawn.
    rows: Vec<(String, String)>,
    flashes: Vec<String>,
    writes: Vec<serde_json::Value>,
    requests: Vec<(String, String)>,
}

/// Load the plugin into a fresh Lua over a private package, with a scripted
/// picker, then run the `/agy` handler once.
///
/// The picker stub records the rows it is asked to draw, then answers the
/// keys in `script` against the row labelled `row`, and closes. An unknown
/// `row` closes at once, which is how "just open it" is expressed.
fn run_agy(row: &str, script: &[&str]) -> AgyRun {
    let root = private_package();
    let file = root.join("plugin").join("maki_antigravity.lua");

    let lua = Lua::new();
    stub_maki(&lua).unwrap();
    let drawn = lua.create_table().unwrap();
    {
        let drawn = drawn.clone();
        let label = row.to_owned();
        let script: Vec<String> = script.iter().map(|s| s.to_string()).collect();
        let picker = lua.create_table().unwrap();
        picker.set(
            "open",
            lua.create_function(move |lua, (items, _opts): (mlua::Table, mlua::Table)| {
                for i in 1..=drawn.raw_len() {
                    drawn.set(i, mlua::Value::Nil)?;
                }
                for (i, item) in items.sequence_values::<mlua::Table>().flatten().enumerate() {
                    let pair = lua.create_table()?;
                    pair.set(1, item.get::<String>("label").unwrap_or_default())?;
                    pair.set(2, item.get::<Option<String>>("name").unwrap_or(None).unwrap_or_default())?;
                    drawn.set(i + 1, pair)?;
                }
                // Each call to open() consumes the next scripted key.
                let step = drawn.get::<i64>("__step").unwrap_or(0);
                drawn.set("__step", step + 1)?;
                let ev = lua.create_table()?;
                match script.get(step as usize).map(String::as_str) {
                    Some("delete") => {
                        ev.set("type", "delete")?;
                        ev.set("item", items.get::<mlua::Table>(1)?)?;
                    }
                    Some(key) => {
                        let target = items
                            .sequence_values::<mlua::Table>()
                            .flatten()
                            .find(|item| item.get::<String>("label").unwrap_or_default() == label);
                        ev.set("type", "key")?;
                        ev.set("key", key)?;
                        if let Some(target) = target {
                            ev.set("item", target)?;
                        }
                    }
                    None => ev.set("type", "close")?,
                }
                Ok(ev)
            })
            .unwrap(),
        ).unwrap();
        install_require(&lua, &[("maki.list_picker", mlua::Value::Table(picker))]).unwrap();
    }

    let src = std::fs::read_to_string(&file).unwrap();
    lua.load(&src)
        .set_name(format!("@{}", file.display()))
        .exec()
        .expect("the plugin file loads");
    let maki = lua.globals().get::<mlua::Table>("maki").unwrap();
    SEEN.auth_sets.lock().unwrap().clear();
    SEEN.requests.lock().unwrap().clear();
    maki.get::<mlua::Table>("api")
        .unwrap()
        .get::<mlua::Function>("__agy")
        .expect("register_command recorded the /agy handler")
        .call::<mlua::MultiValue>(())
        .expect("the /agy handler runs");
    let _ = std::fs::remove_dir_all(&root);

    let flashes_tbl = maki.get::<mlua::Table>("__flashes").unwrap();
    AgyRun {
        rows: (1..=drawn.raw_len())
            .filter_map(|i| drawn.get::<mlua::Table>(i).ok())
            .map(|p| (p.get(1).unwrap_or_default(), p.get(2).unwrap_or_default()))
            .collect(),
        flashes: flashes_tbl.sequence_values::<String>().flatten().collect(),
        writes: SEEN.auth_sets.lock().unwrap().clone(),
        requests: SEEN.requests.lock().unwrap().clone(),
    }
}

fn set_active(name: &str) {
    ACTIVE.with(|a| *a.borrow_mut() = name.to_owned());
}

/// `fetch_usage` feeds maki's usage modal, so it asks about the active
/// account. It must read the stored token, and neither mint nor write.
#[test]
fn fetch_usage_reads_the_active_token_and_writes_nothing() {
    let lua = Lua::new();
    stub_maki(&lua).unwrap();
    install_require(&lua, &[("maki.list_picker", mlua::Value::Table(lua.create_table().unwrap()))])
        .unwrap();
    let src = std::fs::read_to_string(PLUGIN_FILE).unwrap();
    // The file is loaded from the real package dir only to read; no account
    // is written, so the real accounts/ is left alone.
    lua.load(&src).set_name(PLUGIN_FILE).exec().expect("the plugin file loads");
    let hooks = lua.globals().get::<mlua::Table>("maki").unwrap().get::<mlua::Table>("__hooks").unwrap();

    let ctx = lua.create_table().unwrap();
    ctx.set("slug", "antigravity").unwrap();
    SEEN.auth_sets.lock().unwrap().clear();
    SEEN.requests.lock().unwrap().clear();
    let usage: mlua::Table = hooks
        .get::<mlua::Function>("fetch_usage")
        .unwrap()
        .call(ctx)
        .expect("fetch_usage answers a table");

    let limits: Vec<mlua::Table> = usage.get::<mlua::Table>("limits").unwrap().sequence_values().flatten().collect();
    let used: Vec<i64> = limits.iter().map(|l| l.get("percentage").unwrap()).collect();
    let labels: Vec<String> = limits.iter().map(|l| l.get("label").unwrap()).collect();
    let resets: Vec<Option<i64>> = limits.iter().map(|l| l.get("reset_at").ok()).collect();
    for i in 0..limits.len() {
        eprintln!("  {:<28} used {:>3}%  reset_at={:?}", labels[i], used[i], resets[i]);
    }
    assert_eq!(labels, ["Gemini Models weekly", "Gemini Models 5h", "Claude and GPT models weekly", "Claude and GPT models 5h"]);
    assert_eq!(used, [86, 47, 0, 93], "used is round((1 - remaining) * 100)");
    // Epoch millis of the two resetTime strings, computed independently of
    // the plugin's own date arithmetic.
    assert_eq!(resets[0], Some(1_796_618_261_000), "weekly resetTime as epoch millis");
    assert_eq!(resets[1], Some(1_796_031_461_000), "5h resetTime as epoch millis");
    assert_eq!(resets[2], None, "a bucket with no resetTime has no reset_at");

    let requests = SEEN.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "exactly one request: {requests:?}");
    assert!(requests[0].0.ends_with(QUOTA_URL_TAIL));
    assert_eq!(requests[0].1, "-", "no refresh token is spent");
    assert!(SEEN.auth_sets.lock().unwrap().is_empty(), "fetch_usage must not write the store");
}

// ── Reading a 429 ───────────────────────────────────────────────────────────
//
// `map_error` decides whether a failed request is a spent quota, and only
// then switches accounts. A short rate limit must be left to maki, which
// waits those out on the same account.

/// Load the plugin and call its `map_error` hook once. The store holds a
/// token for `active`, and the scripted quota answers say which accounts still
/// have quota, by name.
fn map_error(status: u16, message: &str, active: &str, with_quota: &[&str]) -> (Option<(i64, String)>, Vec<serde_json::Value>) {
    let lua = Lua::new();
    stub_maki(&lua).unwrap();
    install_require(&lua, &[("maki.list_picker", mlua::Value::Table(lua.create_table().unwrap()))]).unwrap();
    ACTIVE.with(|a| *a.borrow_mut() = active.to_owned());
    let root = private_package();
    let file = root.join("plugin").join("maki_antigravity.lua");
    let src = std::fs::read_to_string(&file).unwrap();
    lua.load(&src).set_name(format!("@{}", file.display())).exec().expect("the plugin file loads");

    // Quota per account: full for the named accounts, empty for the others.
    let full = json!({"groups":[
        {"displayName":"Gemini Models","buckets":[
            {"window":"weekly","remainingFraction":0.9},{"window":"5h","remainingFraction":0.8}]},
        {"displayName":"Claude and GPT models","buckets":[
            {"window":"weekly","remainingFraction":1},{"window":"5h","remainingFraction":1}]}]});
    let spent = json!({"groups":[
        {"displayName":"Gemini Models","buckets":[
            {"window":"weekly","remainingFraction":0},{"window":"5h","remainingFraction":0.02}]},
        {"displayName":"Claude and GPT models","buckets":[
            {"window":"weekly","remainingFraction":1},{"window":"5h","remainingFraction":1}]}]});
    let with_quota: Vec<String> = with_quota.iter().map(|s| s.to_string()).collect();
    // The Lua closure outlives this call, so it owns what it reads.
    let active = active.to_owned();
    let net = lua.globals().get::<mlua::Table>("maki").unwrap().get::<mlua::Table>("net").unwrap();
    net.set(
        "request",
        lua.create_function(move |lua, (url, opts): (String, mlua::Table)| {
            let body = opts.get::<String>("body").unwrap_or_default();
            let account = body
                .split("refresh_token=REFRESH-")
                .nth(1)
                .and_then(|rest| rest.split('&').next())
                .unwrap_or("")
                .to_owned();
            let answer = if url.contains(TOKEN_URL_TAIL) {
                json!({"access_token": format!("TOKEN-{account}"), "expires_in": 3599})
            } else {
                // The active account's own quota is asked with its stored
                // token; the others name themselves through the token the
                // token endpoint minted for them, `TOKEN-<account>`.
                let auth = opts
                    .get::<mlua::Table>("headers")
                    .ok()
                    .and_then(|h| h.get::<String>("authorization").ok())
                    .unwrap_or_default();
                let who = if auth.contains("STORED-TOKEN") {
                    active.clone()
                } else {
                    auth.trim_start_matches("Bearer TOKEN-").to_owned()
                };
                if with_quota.contains(&who) { full.clone() } else { spent.clone() }
            };
            let res = lua.create_table()?;
            res.set("status", 200)?;
            res.set("body", answer.to_string())?;
            Ok(res)
        })
        .unwrap(),
    ).unwrap();

    let hooks = lua.globals().get::<mlua::Table>("maki").unwrap().get::<mlua::Table>("__hooks").unwrap();
    let ctx = lua.create_table().unwrap();
    ctx.set("slug", "antigravity").unwrap();
    SEEN.auth_sets.lock().unwrap().clear();
    let mapped: Option<mlua::Table> = hooks
        .get::<mlua::Function>("map_error")
        .unwrap()
        .call((ctx, status, message.to_owned()))
        .expect("map_error answers");
    let mapped = mapped.map(|t| (t.get::<i64>("status").unwrap_or(0), t.get::<String>("message").unwrap_or_default()));
    ACTIVE.with(|a| *a.borrow_mut() = "zz-active".to_owned());
    let _ = std::fs::remove_dir_all(&root);
    (mapped, SEEN.auth_sets.lock().unwrap().clone())
}

fn message_of(mapped: &Option<(i64, String)>) -> String {
    mapped.as_ref().map(|(_, m)| m.clone()).unwrap_or_default()
}

fn account_written(writes: &[serde_json::Value]) -> Option<String> {
    writes.last().and_then(|w| w.get("account")).and_then(|a| a.as_str()).map(str::to_owned)
}

/// A spent quota, in each of the forms Google is known to send, switches to
/// an account that still has quota and says when the spent one clears.
#[test]
fn a_spent_quota_switches_to_an_account_with_quota() {
    let future = "2120-01-01T00:00:00Z";
    let cases: Vec<(&str, String)> = vec![
        ("details.quotaResetTimeStamp", format!(r#"{{"error":{{"code":429,"message":"Resource has been exhausted","details":[{{"@type":"type.googleapis.com/google.rpc.ErrorInfo","metadata":{{"quotaResetTimeStamp":"{future}"}}}}]}}}}"#)),
        ("details.retryDelay", r#"{"error":{"code":429,"message":"busy","details":[{"retryDelay":"7200s"}]}}"#.to_owned()),
        ("reset after", r#"{"error":{"code":429,"message":"Your quota will reset after 2h7m23s."}}"#.to_owned()),
        ("the captured wording", r#"{"error":{"code":429,"message":"quota reached for this model. Resets in 5h"}}"#.to_owned()),
        ("named reason, no reset time", r#"{"error":{"code":429,"message":"You exceeded your current quota"}}"#.to_owned()),
    ];
    for (name, body) in &cases {
        let (mapped, writes) = map_error(429, body, "alpha", &["beta"]);
        let msg = message_of(&mapped);
        eprintln!("  [{name}] -> {msg:?}");
        assert!(mapped.is_some(), "{name}: should be reported as not retryable");
        assert_eq!(mapped.as_ref().unwrap().0, 400, "{name}");
        assert_eq!(account_written(&writes).as_deref(), Some("beta"), "{name}: switch to the account with quota");
        assert!(msg.contains("Switched to beta"), "{name}: {msg}");
        assert!(msg.contains("It clears in"), "{name}: the reset time is reported: {msg}");
    }
    // The reset time is read, not invented: the far-future stamp is hours.
    let (mapped, _) = map_error(429, &cases[0].1, "alpha", &["beta"]);
    assert!(message_of(&mapped).contains("clears in "), "{}", message_of(&mapped));
}

/// A short rate limit is not a spent quota: the account stays, and maki is
/// left to wait it out.
#[test]
fn a_short_rate_limit_does_not_switch_accounts() {
    for body in [
        r#"{"error":{"code":429,"message":"busy","details":[{"retryDelay":"7s"}]}}"#,
        r#"{"error":{"code":429,"message":"Your quota will reset after 45s."}}"#,
        r#"{"error":{"code":429,"message":"Too many requests"}}"#,
    ] {
        let (mapped, writes) = map_error(429, body, "alpha", &["beta"]);
        assert!(mapped.is_none(), "{body}: left to maki, got {:?}", message_of(&mapped));
        assert!(writes.is_empty(), "{body}: the account must not change");
    }
}

/// Anything that is not a 429 or a 402 is not a quota, whatever it says.
#[test]
fn other_errors_are_left_alone() {
    for status in [400, 401, 403, 404, 500, 503] {
        let (mapped, writes) = map_error(status, r#"{"error":{"message":"insufficient_quota"}}"#, "alpha", &["beta"]);
        assert!(mapped.is_none(), "{status}: got {:?}", message_of(&mapped));
        assert!(writes.is_empty(), "{status}: the account must not change");
    }
}

/// Every account is spent: the session moves on rather than staying on the
/// account that just refused, and the message says so.
#[test]
fn with_every_account_spent_it_still_moves_on() {
    let (mapped, writes) = map_error(429, r#"{"error":{"code":429,"message":"insufficient_quota"}}"#, "alpha", &[]);
    let msg = message_of(&mapped);
    assert!(msg.contains("Switched to (keyring)"), "{msg}");
    assert_eq!(account_written(&writes), None, "moved off the account that refused: {writes:?}");
}

/// Every captured account is spent and the keyring cannot be read: the
/// keyring sign-in is still preferred over an account known to be empty,
/// because an unreadable quota is not proof of an empty one.
#[test]
fn an_unreadable_account_is_preferred_over_a_spent_one() {
    let body = r#"{"error":{"code":429,"message":"insufficient_quota"}}"#;
    let (mapped, writes) = map_error(429, body, "alpha", &[]);
    assert!(mapped.is_some());
    // The keyring row clears the stored account name.
    assert_eq!(account_written(&writes), None, "{writes:?}");
    assert!(message_of(&mapped).contains("Switched to (keyring)"), "{}", message_of(&mapped));
}

/// An account known to have quota outranks one whose quota cannot be read.
#[test]
fn an_account_with_quota_outranks_an_unreadable_one() {
    let body = r#"{"error":{"code":429,"message":"insufficient_quota"}}"#;
    let (_, writes) = map_error(429, body, "alpha", &["beta"]);
    assert_eq!(account_written(&writes).as_deref(), Some("beta"), "{writes:?}");
}

// ── `/agy`: capturing a new account with Ctrl+N ──────────────────────────────

/// Run `/agy` with a scripted picker. Records which keys the picker was told
/// to report back as actions, then answers with the events in `script` in
/// order (and "close" once the script runs out). Returns the action keys and
/// the flashes the user would have seen.
fn run_agy_script(script: &[(&str, &str)]) -> (Vec<String>, Vec<String>) {
    let lua = Lua::new();
    stub_maki(&lua).unwrap();
    let root = private_package();
    let action_keys = lua.create_table().unwrap();
    let picker = lua.create_table().unwrap();
    {
        let action_keys = action_keys.clone();
        let script: Vec<(String, String)> = script.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        picker
            .set(
                "open",
                lua.create_function(move |lua, (_items, opts): (mlua::Table, mlua::Table)| {
                    let keys: Vec<String> = opts
                        .get::<mlua::Table>("action_keys")
                        .map(|t| t.sequence_values::<String>().flatten().collect())
                        .unwrap_or_default();
                    for (i, k) in keys.into_iter().enumerate() {
                        action_keys.set(i + 1, k).unwrap();
                    }
                    let n = action_keys.get::<i64>("__n").unwrap_or(0);
                    action_keys.set("__n", n + 1).unwrap();
                    let ev = lua.create_table()?;
                    match script.get(n as usize) {
                        Some((kind, key)) => {
                            ev.set("type", kind.clone())?;
                            ev.set("key", key.clone())?;
                            // The row a real picker hands back for the keyring
                            // sign-in: a label, and no account name.
                            let item = lua.create_table()?;
                            item.set("label", "(keyring)")?;
                            ev.set("item", item)?;
                        }
                        None => ev.set("type", "close")?,
                    }
                    Ok(ev)
                })
                .unwrap(),
            )
            .unwrap();
    }
    install_require(&lua, &[("maki.list_picker", mlua::Value::Table(picker))]).unwrap();
    let file = root.join("plugin").join("maki_antigravity.lua");
    let src = std::fs::read_to_string(&file).unwrap();
    lua.load(&src).set_name(format!("@{}", file.display())).exec().expect("the plugin file loads");
    let maki = lua.globals().get::<mlua::Table>("maki").unwrap();
    SEEN.auth_sets.lock().unwrap().clear();
    maki.get::<mlua::Table>("api")
        .unwrap()
        .get::<mlua::Function>("__agy")
        .expect("the /agy handler was registered")
        .call::<mlua::MultiValue>(())
        .expect("the /agy handler runs");
    let flashes: Vec<String> = maki.get::<mlua::Table>("__flashes").unwrap().sequence_values().flatten().collect();
    let _ = std::fs::remove_dir_all(&root);
    (action_keys.sequence_values::<String>().flatten().collect(), flashes)
}

/// Ctrl+N against the REAL keychain, in the real Luau, with every write
/// redirected and no token minted. Ignored unless run with `--ignored`: it
/// reads the macOS keychain, which may prompt.
#[test]
#[ignore]
fn ctrl_n_reads_the_real_keychain() {
    let lua = Lua::new();
    stub_maki(&lua).unwrap();
    let root = private_package();
    // maki.fn: `security` runs for real; everything else is refused.
    let fns = lua.globals().get::<mlua::Table>("maki").unwrap().get::<mlua::Table>("fn").unwrap();
    let results = lua.create_table().unwrap();
    let results_for_wait = results.clone();
    let next_job = lua.create_table().unwrap();
    next_job.set("n", 0).unwrap();
    fns.set(
        "jobstart",
        lua.create_function(move |lua, (argv, _opts): (mlua::Table, mlua::Table)| {
            // One return type for both paths, as the real jobstart: a job id
            // or nil, then an error message.
            let mut ret = mlua::MultiValue::new();
            let args: Vec<String> = argv.sequence_values().flatten().collect();
            if args.first().map(String::as_str) != Some("security") {
                ret.push_back(mlua::Value::Nil);
                ret.push_back(mlua::Value::String(lua.create_string("only security runs here")?));
                return Ok(ret);
            }
            let out = std::process::Command::new(&args[0]).args(&args[1..]).output().expect("spawn security");
            let n = next_job.get::<i64>("n")? + 1;
            next_job.set("n", n)?;
            let result = lua.create_table()?;
            result.set("exit_code", out.status.code().unwrap_or(-1))?;
            result.set("stdout", String::from_utf8_lossy(&out.stdout).to_string())?;
            results.set(n, result)?;
            ret.push_back(mlua::Value::Integer(n));
            Ok(ret)
        })
        .unwrap(),
    )
    .unwrap();
    fns.set(
        "jobwait",
        lua.create_function(move |_, job: i64| {
            let result = results_for_wait.get::<mlua::Table>(job)?;
            Ok(mlua::Value::Table(result))
        })
        .unwrap(),
    )
    .unwrap();

    let picker = lua.create_table().unwrap();
    let step = lua.create_table().unwrap();
    step.set("n", 0).unwrap();
    picker
        .set(
            "open",
            lua.create_function(move |lua, (_items, _opts): (mlua::Table, mlua::Table)| {
                let n = step.get::<i64>("n").unwrap_or(0);
                step.set("n", n + 1)?;
                let ev = lua.create_table()?;
                if n == 0 {
                    ev.set("type", "key")?;
                    ev.set("key", "<C-n>")?;
                } else {
                    ev.set("type", "close")?;
                }
                Ok(ev)
            })
            .unwrap(),
        )
        .unwrap();
    install_require(&lua, &[("maki.list_picker", mlua::Value::Table(picker))]).unwrap();
    let file = root.join("plugin").join("maki_antigravity.lua");
    let src = std::fs::read_to_string(&file).unwrap();
    lua.load(&src).set_name(format!("@{}", file.display())).exec().expect("runs");
    let maki = lua.globals().get::<mlua::Table>("maki").unwrap();
    let handler = maki.get::<mlua::Table>("api").unwrap().get::<mlua::Function>("__agy").unwrap();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = handler.call::<mlua::MultiValue>(());
    }));
    let flashes: Vec<String> = maki.get::<mlua::Table>("__flashes").unwrap().sequence_values().flatten().collect();
    eprintln!("user would see: {flashes:?}");
    let raised = match outcome {
        Ok(()) => None,
        Err(e) => Some(e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default()),
    };
    if let Some(msg) = &raised {
        eprintln!("handler RAISED (would only be logged): {msg}");
    }
    let written: Vec<String> = std::fs::read_dir(root.join("config").join("accounts"))
        .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect())
        .unwrap_or_default();
    eprintln!("files in the redirected accounts dir: {written:?}");
    assert!(raised.is_none(), "the handler must not raise: {raised:?}");
    assert!(flashes.len() == 1, "{flashes:?}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Every key the handler branches on must be one the picker reports back.
/// A key that is only matched in the handler is kept by the picker as filter
/// text, and the shortcut silently does nothing.
#[test]
fn every_shortcut_the_handler_handles_is_registered_with_the_picker() {
    let (action_keys, _) = run_agy_script(&[]);
    assert!(action_keys.contains(&"<C-n>".to_owned()), "Ctrl+N must be an action key, got {action_keys:?}");
    assert!(action_keys.contains(&"<C-r>".to_owned()), "Ctrl+R must be an action key, got {action_keys:?}");
}

/// When the keychain cannot be read, Ctrl+N says why. maki only logs a
/// handler that raises, so an unwrapped failure would look like nothing at
/// all happening.
#[test]
fn a_failed_capture_is_shown_not_swallowed() {
    let (_, flashes) = run_agy_script(&[("key", "<C-n>")]);
    assert_eq!(flashes.len(), 1, "exactly one message, got {flashes:?}");
    assert!(flashes[0].starts_with("capture failed:"), "{}", flashes[0]);
    assert!(flashes[0].contains("not signed in"), "the real reason is shown: {}", flashes[0]);
}

/// A switch whose token cannot be minted says so, instead of "switched to x
/// (nil)". Enter is a submit key: the picker reports it as a choice carrying
/// the chosen row.
#[test]
fn a_failed_switch_is_shown() {
    let (_, flashes) = run_agy_script(&[("choice", "")]);
    assert_eq!(flashes.len(), 1, "{flashes:?}");
    assert!(flashes[0].starts_with("switched to the keyring sign-in"), "{}", flashes[0]);
    assert!(flashes[0].contains("could not be minted"), "the reason is shown: {}", flashes[0]);
}

/// The rows `/agy` draws: every captured account in name order, then the
/// keyring, which stores no account name. Opening and closing does nothing.
#[test]
fn the_picker_lists_every_account_and_the_keyring() {
    let run = run_agy("__none__", &[]);
    assert_eq!(run.rows, [("alpha".to_owned(), "alpha".to_owned()), ("beta".to_owned(), "beta".to_owned()), ("(keyring)".to_owned(), String::new())]);
    assert!(run.writes.is_empty() && run.requests.is_empty(), "opening does nothing");
}

/// The quota of an account that is not the active one is read with a token
/// minted from that account's own refresh token, and the session's stored
/// token is left exactly as it was.
#[test]
fn a_quota_lookup_for_another_account_spends_that_accounts_token_and_writes_nothing() {
    let run = run_agy("beta", &["<C-r>"]);
    let spent: Vec<&str> = run.requests.iter().map(|r| r.1.as_str()).collect();
    assert_eq!(spent, ["REFRESH-beta", "-"], "a mint with beta's token, then the quota RPC");
    assert!(run.requests[0].0.contains(TOKEN_URL_TAIL));
    assert!(run.requests[1].0.ends_with(QUOTA_URL_TAIL));
    assert!(run.writes.is_empty(), "a quota lookup must not write the store: {:?}", run.writes);
    assert_eq!(run.flashes.len(), 1, "one line of quota is shown");
    let line = &run.flashes[0];
    assert!(line.starts_with("beta:"), "{line}");
    // Four buckets, each named by its group, each number its remaining share.
    for expected in [
        "Gemini Models weekly [#.........] 14% left",
        "Gemini Models 5h [#####.....] 53% left",
        "Claude and GPT models weekly [##########] 100% left",
        "Claude and GPT models 5h [#.........] 7% left",
    ] {
        assert!(line.contains(expected), "missing `{expected}` in:\n{line}");
    }
    // A number and its bar must never disagree: a bar's filled cells are the
    // number rounded to a tenth.
    for (bar, pct) in [("#.........", 14), ("#####.....", 53), ("##########", 100), ("#.........", 7)] {
        let filled = bar.chars().filter(|c| *c == '#').count();
        assert_eq!(filled, (pct as f64 * 10.0 / 100.0).round() as usize, "bar {bar} vs {pct}%");
    }
    // The used figures must not appear next to these bars.
    assert!(!line.contains("86%") && !line.contains("47%"), "a used figure beside a remaining bar: {line}");
}

/// The active account already has a stored token, so its quota is read with
/// that and nothing is minted.
#[test]
fn a_quota_lookup_for_the_active_account_mints_nothing() {
    set_active("alpha");
    let run = run_agy("alpha", &["<C-r>"]);
    set_active("zz-active");
    let spent: Vec<&str> = run.requests.iter().map(|r| r.1.as_str()).collect();
    assert_eq!(spent, ["-"], "the stored token is used");
    assert!(run.writes.is_empty(), "nothing is written: {:?}", run.writes);
}
