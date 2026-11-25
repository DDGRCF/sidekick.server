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
