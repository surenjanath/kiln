# Security Policy

Kiln is a local-first model server and agent studio designed to run on loopback (`127.0.0.1:11435`).

## Security Model & Protections

1. **Per-Installation Auth Token (`~/.config/kiln/token`)**
   - On first run, Kiln generates a 256-bit random hex token and writes it to `~/.config/kiln/token` with `0600` permissions on Unix (and user-only `icacls` permissions on Windows; overrideable via `KILN_AUTH_TOKEN` or `KILN_TOKEN_FILE`).
   - All management, RAG, Swarm, Research, and MCP endpoints (`/kiln/*` and `/mcp`) require authentication via `Authorization: Bearer <token>`, `X-Kiln-Token: <token>`, or the `HttpOnly; SameSite=Strict` session cookie.
   - `GET /` **only** embeds the auth token `<meta>` tag and sets `kiln_session` when the peer TCP address (`ConnectInfo<SocketAddr>`) and `Host` header are loopback and no `X-Forwarded-For` / `Forwarded` proxy header is present. Remote/LAN clients never receive the token automatically.
   - On loopback, OpenAI (`/v1/*`), Ollama (`/api/*`), `/health`, and `/metrics` remain drop-in compatible by default. Set `require_api_auth = true` under `[server]` in `kiln.toml` to require `Authorization: Bearer <token>` on `/v1/*`, `/api/*`, and `/metrics` too — this is **enabled automatically** whenever Kiln binds to a non-loopback interface.

2. **Strict Same-Origin CORS & DNS-Rebinding Protection**
   - Kiln never sends `Access-Control-Allow-Origin: *`.
   - Every request's `Host` header is validated against loopback (`127.0.0.1`, `localhost`, `[::1]`), an explicit non-wildcard `server.host`, or explicit entries in `server.allowed_hosts` to block DNS rebinding.
   - Any cross-origin `OPTIONS` preflight or state-changing request (`POST`, `PUT`, `PATCH`, `DELETE`) with a foreign `Origin` (including different local ports) is rejected with `403 Forbidden`.

3. **Opt-In Sandbox Shell & Test Execution + Deny-by-Default macOS Seatbelt**
   - Arbitrary command execution (`POST /kiln/sandbox/{id}/exec`, Swarm `run_command`, MCP `kiln_sandbox_exec`, AND running model-written JS/Python test scripts in `verify_sandbox`) is **disabled by default** (`allow_shell_exec = false`). Only static HTML/CSS/JSON checks and parse-only `node --check` run when disabled.
   - Opt in explicitly via `allow_shell_exec = true` in `~/.config/kiln/kiln.toml`, `kiln serve --allow-shell-exec`, `KILN_ALLOW_SHELL_EXEC=1`, or the **Settings** dialog in Kiln Studio.
   - On **macOS**, opted-in commands and test runners execute inside Apple's kernel-enforced `/usr/bin/sandbox-exec -p <profile>` (passed inline — never written to a writable directory):
     - Starts from **`(deny default)`** — blocks reading `$HOME`, browser cookies, dotfiles, Keychains, LaunchServices/AppleEvents (`mach-lookup`), and all network access (`(deny network*)`).
     - Allows reads only of system paths, detected dev toolchains (`node`/`python3`/`cargo`), and the sandbox directory; allows writes exclusively inside the sandbox directory, `/dev/null`, and `/dev/tty`.
     - Explicitly denies executing `/usr/bin/open`, `/usr/bin/osascript`, `/bin/launchctl`, and `/usr/sbin/diskutil`.
   - On **Linux**, opted-in commands and test runners execute inside **Bubblewrap (`bwrap`)** with `--unshare-net`, `--unshare-pid`, `--die-with-parent`, read-only `/usr` & library binds, an isolated `/tmp`, NO host `$HOME` mount, and write access exclusively to the sandbox directory. If `bwrap` is not installed, Kiln refuses to enable or run shell execution.
   - On **Windows**, sandbox shell execution is refused cleanly until an OS-level process jail is implemented.

4. **Sandboxed Preview Iframes & Top-Level CSP Sandbox**
   - Model-generated previews inside Swarm Studio (`#sb-preview-iframe`) and Chat Canvas (`#art-iframe`) render with `sandbox="allow-scripts"`.
   - Every preview response (`/kiln/sandbox/{id}/preview/*`) ALSO sends `Content-Security-Policy: default-src 'self' 'unsafe-inline' 'unsafe-eval' data: blob:; connect-src 'none'; frame-ancestors 'self'; sandbox allow-scripts`, forcing an opaque unique origin even if opened directly in a top-level browser tab.

5. **DNS-Pinning SSRF Protection (`web_fetch` & URL Ingestion)**
   - Outbound URL fetches (`web_fetch`, Knowledge Base URL ingestion, and Deep Research page reads) use a custom connect-time `reqwest::dns::Resolve` (`FilteringDnsResolver`) installed on the HTTP client, eliminating DNS-rebinding TOCTOU windows and checking **every** resolved IP on both the initial request and every HTTP redirect hop.
   - Blocks non-HTTP(S) schemes, embedded URL credentials, `.local` / `.localhost` / `.internal` / cloud metadata hostnames, `0.0.0.0/8`, loopback (`127.0.0.0/8`, `::1`, `::ffff:127.0.0.0/104`), RFC1918 private (`10/8`, `172.16/12`, `192.168/16`), link-local / metadata (`169.254.0.0/16`, `fe80::/10`), CGNAT (`100.64.0.0/10`), IPv6 ULA (`fc00::/7`), deprecated IPv4-compatible IPv6 (`::a.b.c.d`), NAT64 (`64:ff9b::/96`, `64:ff9b:1::/48`), Teredo (`2001:0000::/32`), and private 6to4 (`2002::/16`).

6. **Allowlisted `llama-server` Tuning Flags**
   - `PUT /kiln/config/model` validates `extra_args` against a strict allowlist of safe numeric/inference tuning flags (`-fa`, `-b`, `-ub`, `-t`, `-ngl`, `--reasoning-effort`, etc.) and rejects arbitrary flags such as `--chat-template-file`, `--slot-save-path`, `--lora`, `--host`, or `--port`.

## Binding Beyond Loopback

By default Kiln listens on `127.0.0.1`. If you bind to a LAN address or `0.0.0.0`:
- Add each hostname/IP clients will use to `server.allowed_hosts` in `~/.config/kiln/kiln.toml` (otherwise DNS-rebinding protection rejects non-loopback `Host` headers).
- `/v1/*`, `/api/*`, and `/metrics` automatically require `Authorization: Bearer <token>` (from `~/.config/kiln/token`).
- `GET /` will not auto-embed the token for non-loopback peers.
- Place Kiln behind a TLS reverse proxy and keep `allow_shell_exec = false`.

## Reporting a Vulnerability

Please report security issues privately via GitHub Security Advisories at https://github.com/surenjanath/kiln/security/advisories/new rather than opening a public issue.
