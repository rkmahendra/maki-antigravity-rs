<h1><img src="assets/antigravity-logo.svg" alt="Antigravity" width="40" align="absmiddle"> maki-antigravity-rs</h1>

Use Google Antigravity in [maki](https://github.com/tontinton/maki). The
package adds an `antigravity` provider that signs in with your Antigravity CLI
(`agy`) account. Antigravity speaks the Gemini request format inside a Cloud
Code Assist envelope, so a small loopback proxy wraps each request and unwraps
each streamed chunk. maki's own Gemini support handles everything else.

This fork of [maki-antigravity](https://github.com/bzzimmy/maki-antigravity)
replaces the Python proxy with a native Rust binary. It idles at a few MB
instead of ~25 MB and needs no Python on `PATH`. It is for one machine: clone,
build once, and run.

## Requirements

- maki 0.7.0 or newer
- [agy](https://antigravity.google/docs/cli/install), signed in once
- Rust toolchain (1.85 or newer), to build the proxy
- [just](https://just.systems/), to run the install and check recipes
- macOS, or Linux with `secret-tool` (libsecret)

## Install

Build the proxy and put it where the plugin looks for it:

```sh
git clone https://github.com/rkmahendra/maki-antigravity-rs.git
cd maki-antigravity-rs
just install
```

`just install` builds the proxy, copies it to
`~/.config/maki/plugins/antigravity/antigravity-proxy`, and makes the
`accounts/` directory beside it. Run it again after any change to the proxy,
then restart maki: a running maki keeps the proxy it started with.

Then add the package in `~/.config/maki/init.lua`:

```lua
maki.pack.add({
  { src = "https://github.com/rkmahendra/maki-antigravity-rs", version = "main" },
})
```

For local development, point `src` at your local clone or symlink the
repository into `~/.local/share/maki/site/pack/local/start/maki-antigravity-rs`.

maki asks once to approve the permissions and the `antigravity` provider name.
If the original maki-antigravity is also installed, remove it, since both
register the `antigravity` slug and both try to bind port 51123.

## Setup

Run `agy` and sign in, if you have not yet. Then check that maki can use it:

```
maki auth login antigravity
```

The plugin reads the agy sign-in from the system keyring (the macOS Keychain
or Secret Service) and never changes it. macOS may ask once whether `security`
can read the `gemini` item. maki keeps its own short-lived access token in its
state directory and renews it from the agy sign-in when it expires.

Pick a model with `/model`. The catalog comes from your account at runtime,
matching `agy models`, for example `antigravity/gemini-4-neon-xhigh`,
`antigravity/gemini-3.8-flash-high`, or `antigravity/claude-opus-5-5-medium`.

`maki auth logout antigravity` removes maki's token. The agy sign-in stays.

## Multiple accounts

Quota is per account, so several accounts can be chained: when one is used
up, the plugin switches to the next captured account automatically, and the
message you were sending just needs to be sent again.

Run `/agy` to manage accounts in a picker:

- **Enter** switches to the account under the cursor.
- **Ctrl+N** captures the current agy keyring sign-in as a new account,
  named after its email, and switches to it.
- **Ctrl+D** deletes the account under the cursor.
- **Ctrl+R** shows the quota of the account under the cursor.
- **Esc** closes.

To add accounts: sign in with `agy` (once per account), then press Ctrl+N
in the `/agy` picker each time. The `(keyring)` row is the live agy
sign-in; picking it returns to that.

Each captured sign-in is a file in
`~/.config/maki/plugins/antigravity/accounts/`, with mode 0600. That is
where a refresh token lives, in plain text; the directory is yours alone.

When Google answers that a quota is spent, the plugin reads the reset time
from the answer and switches to another account: first one whose quota is
still whole in every window, then one whose quota could not be read (an
unreadable quota is not proof of an empty one), and only then one known to be
empty. The error message says which account it switched to and when the spent
one clears; send the message again to continue. A short rate limit, one that
clears within two minutes, is left for maki to wait out on the same account.

## Checking quota

`/usage` (also `Ctrl+R`) shows the active account's four limits: a weekly and
a 5-hour bucket for the Gemini models, and the same pair for Claude and GPT,
each with how much is used and when it resets. In `/agy`, `Ctrl+R` on a row
shows that account's quota, for any account and without changing the one in
use.

## How requests flow

The plugin starts `antigravity-proxy` from
`~/.config/maki/plugins/antigravity/` as a plugin job, listening on
`127.0.0.1:51123`, and points maki's Gemini requests at it with the bearer
token, user agent, and project id as headers. The proxy sets the `xhigh`
thinking level value when needed, adds the ids that Claude and GPT require on
tool calls, wraps the request in the envelope, and posts it to
`daily-cloudcode-pa.googleapis.com` over HTTP/1.1, with no `requestType` and no
`Accept` header, as the official client does. The conversation and trajectory
ids in the request are derived from the model and the first turn, so they stay
the same across a conversation, which lets the provider's prompt cache keep
working. The job ends with maki. A second maki on the same machine cannot bind
the port, so its proxy exits and the first one serves both. If the first maki
quits, restart the second.

## Permissions

The package requests exactly what it uses: `net` (restricted to `127.0.0.1`,
`oauth2.googleapis.com`, and `daily-cloudcode-pa.googleapis.com`) for the
proxy, the Google token endpoint, and Cloud Code Assist; `run` to read the agy
sign-in from the keyring and to start the proxy; and `fs_read` and `fs_write`
to resolve your home directory and read or write captured account files under
`~/.config/maki/plugins/antigravity/accounts/`.

## Development

Clone the repository and run the checks from its root. The Rust tests load
the package through the real maki Lua host. Each test needs a process of its
own, because the provider registry is global, which `just test` takes care
of.

```sh
just check && just lint && just test
```

`just test-live` asks Google for the real quota of the signed-in account,
so it needs a working agy sign-in.

This project is not affiliated with or endorsed by Google. Use it only with
an account and services you are authorized to access.
