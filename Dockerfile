# --- admin console (Next.js static export, embedded into the relay binary) ---
FROM node:24-alpine AS adminui

WORKDIR /src/_admin
COPY _admin/package.json _admin/package-lock.json ./
RUN npm ci
COPY _admin/ ./
RUN npm run build

# --- relay / bridge binaries ---
FROM golang:1.26 AS builder

WORKDIR /src
COPY go.mod go.sum ./
RUN go mod download
COPY . .
# The static export must exist before `go build` because adminui.go embeds ./dist.
COPY --from=adminui /src/_admin/out ./internal/adminui/dist
ARG VERSION=dev
RUN CGO_ENABLED=0 GOOS=linux go build -ldflags "-s -w -X main.version=${VERSION}" -o /out/sidekick-relay ./cmd/sidekick-relay

FROM gcr.io/distroless/static:nonroot
COPY --from=builder /out/sidekick-relay /usr/local/bin/sidekick-relay
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/sidekick-relay"]
CMD ["--config", "/etc/sidekick-relay/relay.toml"]
