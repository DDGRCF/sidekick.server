VERSION ?= dev
LDFLAGS := -X main.version=$(VERSION)
BIN := bin
NPM ?= npm
RELAY_HOST ?= jdserver

.PHONY: all admin-ui generate build deploy-relay test lint tidy clean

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

deploy-relay: admin-ui
	mkdir -p /tmp/sidekick-deploy
	CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build \
	  -ldflags "-s -w -X main.version=$$(date +%Y%m%d)-$$(git rev-parse --short HEAD 2>/dev/null || echo dev)" \
	  -o /tmp/sidekick-deploy/sidekick-relay ./cmd/sidekick-relay
	scp /tmp/sidekick-deploy/sidekick-relay $(RELAY_HOST):/usr/local/bin/.sidekick-relay.new
	ssh $(RELAY_HOST) 'chmod 755 /usr/local/bin/.sidekick-relay.new && mv -f /usr/local/bin/.sidekick-relay.new /usr/local/bin/sidekick-relay && systemctl restart sidekick-relay && sleep 1 && systemctl is-active sidekick-relay'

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
