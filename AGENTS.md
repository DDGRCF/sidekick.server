# sidekick.server

Go backend for sidekick.nvim remote sync: `sidekick-bridge` (local daemon) and
`sidekick-relay` (public relay). Shared protobuf protocol in `proto/`.

## Commands

- `make generate` — regenerate protobuf Go code into `gen/` via `go tool -modfile=tools/go.mod buf generate`
- `make build` — build `bin/sidekick-bridge` and `bin/sidekick-relay` (depends on `admin-ui`)
- `make admin-ui` — `npm ci` + `next build` the admin console in `_admin/`, then stage the
  static export into `internal/adminui/dist` for `go:embed`
- `make test` — `go test -race ./...`
- `make lint` — `golangci-lint run` + `next lint` (in `_admin`) + `go tool buf lint`
- `make tidy` — `go mod tidy`

## Notes

- Codegen tools are pinned via `tool` directives in `tools/go.mod`; invoke them with
  `go tool -modfile=tools/go.mod buf` / `go tool -modfile=tools/go.mod protoc-gen-go`.
- Generated code under `gen/` is committed; never edit by hand.
- `internal/sid` must match `lua/sidekick/cli/session/init.lua` byte-for-byte;
  test vectors come from real Neovim via
  `nvim --headless -u NONE --cmd 'set rtp^=<sidekick.nvim repo>' -l internal/sid/testdata/gen_vectors.lua`.
- `internal/state` reads sidekick.nvim's `stdpath("state")/sidekick` JSON files.

## Deployment: jdserver

Production relay runs on **jdserver** (`ssh jdserver` → `117.72.202.164`, Ubuntu 24.04,
root, systemd). No Docker on that host — deploy the binary directly, not `deploy/docker-compose.yml`.

| What | Where |
|---|---|
| Binary | `/usr/local/bin/sidekick-relay` |
| Config | `/etc/sidekick-relay/relay.toml` (root:sidekick, 0640) |
| State (SQLite + JWT key) | `/var/lib/sidekick-relay/` (sidekick:sidekick, 0750) |
| Unit | `/etc/systemd/system/sidekick-relay.service` (hardened, 512M cap, `Type=simple`) |
| Reverse proxy | Caddy 2.11.9 at `/etc/caddy/Caddyfile`, `systemctl reload caddy` |
| Listen | relay binds `127.0.0.1:8080`; only Caddy is public |
| Public URL | `https://117.72.202.164` (IP-only) |

Deploy loop:

```bash
cd app/server
CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build \
  -ldflags "-s -w -X main.version=$(date +%Y%m%d)" -o /tmp/deploy/sidekick-relay ./cmd/sidekick-relay
scp /tmp/deploy/sidekick-relay jdserver:/usr/local/bin/.sidekick-relay.new
ssh jdserver 'chmod 755 /usr/local/bin/.sidekick-relay.new && \
  mv -f /usr/local/bin/.sidekick-relay.new /usr/local/bin/sidekick-relay && \
  systemctl restart sidekick-relay && sleep 1 && systemctl is-active sidekick-relay'
```

`scp` directly over a running binary fails with "Text file busy" — always upload to a
temp name and `mv` over it.

### HTTPS without a domain (and why filing is irrelevant)

ICP filing applies to **domain names**, not to HTTPS. JD Cloud returns 403 for any request
whose `Host` header is an unregistered domain; plain IP hosts are passed through. So HTTPS
on the bare IP works and needs no filing:

- Let's Encrypt issues 6-day short-lived certs for **IP identifiers** via the `shortlived`
  ACME profile. Caddy needs it explicitly, otherwise it uses its internal CA for IPs:
  `tls { issuer acme { profile shortlived } }`.
- `default_sni 117.72.202.164` in the global block is **required**: a bare-IP client
  (curl, openssl) sends no SNI, and Caddy would otherwise fall back to the machine's internal
  address (`172.16.0.9`) and fail with "no certificate available".
- Do **not** try `sslip.io`/`nip.io`: those are unregistered domains, so the edge 403s the
  ACME HTTP-01 challenge before Caddy ever sees it.

### Host quirks (already worked around; keep them)

- The JD Cloud resolver returns an unreachable IP for `github.com`. `/etc/hosts` pins
  `20.6.7.17 github.com` and `140.82.113.3 github.com` so GitHub OAuth can work at all.
  Backup: `/etc/hosts.bak.*`. Remove the pin only if the resolver is fixed.
- GitHub release downloads stall (~2.5 MB of 40 MB) on that host; fetch binaries locally
  and `scp` them.
- No OAuth app is configured yet, so `gh_allowed_logins` / `admin_logins` hold `DDGRCF` but
  `gh_client_id`/`gh_client_secret` are empty: nobody can log in remotely. The working path is
  a loopback dev login over an SSH tunnel:
  `ssh -L 18080:127.0.0.1:8080 root@117.72.202.164` → `http://127.0.0.1:18080/admin/ui/login/`.
  `dev_login = true` is set for this reason; it is refused for anything arriving through Caddy
  (proxy headers), so it cannot be reached from the public internet.
