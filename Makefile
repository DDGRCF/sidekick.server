VERSION ?= dev
LDFLAGS := -X main.version=$(VERSION)
BIN := bin
NPM ?= npm

.PHONY: all admin-ui generate build test lint tidy clean

all: build

# admin-ui builds the Next.js static export and stages it for go:embed.
# Incremental: next build only re-runs when _admin sources are newer than the export.
ADMIN_SRC := $(shell find _admin/src -type f 2>/dev/null) _admin/next.config.ts \
	_admin/package.json _admin/tsconfig.json _admin/postcss.config.mjs

_admin/node_modules/.package-lock.json: _admin/package-lock.json
	cd _admin && $(NPM) ci

_admin/out/index.html: _admin/node_modules/.package-lock.json $(ADMIN_SRC)
	cd _admin && $(NPM) run build

internal/adminui/dist/index.html: _admin/out/index.html
	rm -rf internal/adminui/dist
	mkdir -p internal/adminui/dist
	cp -a _admin/out/. internal/adminui/dist/
	@touch internal/adminui/dist/.gitkeep $@

admin-ui: internal/adminui/dist/index.html

generate:
	go tool -modfile=tools/go.mod buf generate

build: admin-ui
	go build -ldflags "$(LDFLAGS)" -o $(BIN)/sidekick-bridge ./cmd/sidekick-bridge
	go build -ldflags "$(LDFLAGS)" -o $(BIN)/sidekick-relay ./cmd/sidekick-relay

test:
	go test -race ./...

lint:
	golangci-lint run
	cd _admin && $(NPM) run lint
	go tool -modfile=tools/go.mod buf lint

tidy:
	go mod tidy
	cd tools && go mod tidy

clean:
	rm -rf $(BIN) dist _admin/out _admin/.next internal/adminui/dist
