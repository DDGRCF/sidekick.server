VERSION ?= dev
LDFLAGS := -X main.version=$(VERSION)
BIN := bin

.PHONY: all generate build test lint tidy clean

all: build

generate:
	go tool -modfile=tools/go.mod buf generate

build:
	go build -ldflags "$(LDFLAGS)" -o $(BIN)/sidekick-bridge ./cmd/sidekick-bridge
	go build -ldflags "$(LDFLAGS)" -o $(BIN)/sidekick-relay ./cmd/sidekick-relay

test:
	go test -race ./...

lint:
	golangci-lint run
	go tool -modfile=tools/go.mod buf lint

tidy:
	go mod tidy
	cd tools && go mod tidy

clean:
	rm -rf $(BIN) dist
