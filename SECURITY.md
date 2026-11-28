# Security Policy

Kiln is a local-first model server and agent studio designed to run on loopback (`127.0.0.1:11435`).

## Security Model & Protections

1. **Per-Installation Auth Token (`~/.config/kiln/token`)**
   - On first run, Kiln generates a 256-bit random hex token and writes it to `~/.config/kiln/token` with `0600` file permissions (overrideable via `KILN_AUTH_TOKEN` or `KILN_TOKEN_FILE`).
   - All management, RAG, Swarm, Research, and MCP endpoints (`/kiln/*` and `/mcp`) require authentication via `Authorization: Bearer <token>`, `X-Kiln-Token: <token>`, or the `HttpOnly; SameSite=Strict` session cookie issued to same-origin Kiln Studio requests.
   - OpenAI (`/v1/*`), Ollama (`/api/*`), `/health`, and `/metrics` remain drop-in compatible for local SDKs on loopback.

2. **Strict Same-Origin CORS & DNS-Rebinding Protection**
   - Kiln never sends `Access-Control-Allow-Origin: *`.
   - Every request's `Host` header is validated against loopback (`127.0.0.1`, `localhost`, `[::1]`) or an explicitly configured `server.host` to block DNS rebinding.
   - Any cross-origin `OPTIONS` preflight or state-changing request (`POST`, `PUT`, `PATCH`, `DELETE`) with a foreign `Origin` (including different local ports) is rejected with `403 Forbidden`.

3. **Opt-In Sandbox Shell Execution & macOS Kernel Sandboxing**
   - Arbitrary shell command execution (`POST /kiln/sandbox/{id}/exec`, Swarm `run_command`, and MCP `kiln_sandbox_exec`) is **disabled by default** (`allow_shell_exec = false`).
   - Opt in explicitly via `allow_shell_exec = true` in `~/.config/kiln/kiln.toml`, `kiln serve --allow-shell-exec`, `KILN_ALLOW_SHELL_EXEC=1`, or the **Settings** dialog in Kiln Studio.
   - On macOS, opted-in commands execute inside Apple's kernel-enforced `/usr/bin/sandbox-exec` with a Seatbelt profile that denies all network access (`(deny network*)`), restricts file writes exclusively to the sandbox directory, and blocks reading `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/kiln`, and `~/Library/Keychains`.

4. **Sandboxed Preview Iframes & CSP**
   - Model-generated previews inside Swarm Studio (`#sb-preview-iframe`) and Chat Canvas (`#art-iframe`) render with `sandbox="allow-scripts"` (opaque origin — no access to Kiln's cookies, localStorage, or APIs) and `Content-Security-Policy: default-src 'self' 'unsafe-inline' 'unsafe-eval' data: blob:; connect-src 'none';`.

5. **SSRF Protection on `web_fetch` & URL Ingestion**
   - All outbound URL fetches (`web_fetch`, Knowledge Base URL ingestion, and Deep Research page reads) validate scheme (`http`/`https`), reject local/internal hostnames, resolve DNS prior to connecting, and block loopback (`127.0.0.0/8`, `::1`), RFC1918 private (`10/8`, `172.16/12`, `192.168/16`), link-local / cloud metadata (`169.254.0.0/16`, `fe80::/10`), CGNAT (`100.64.0.0/10`), and IPv6 ULA (`fc00::/7`) addresses, including across HTTP redirects.

## Binding Beyond Loopback

By default Kiln listens on `127.0.0.1`. If you explicitly bind to `0.0.0.0` or a LAN interface, place Kiln behind a TLS reverse proxy and keep `allow_shell_exec = false`.

## Reporting a Vulnerability

Please report security issues privately via GitHub Security Advisories at https://github.com/surenjanath/kiln/security/advisories/new rather than opening a public issue.
