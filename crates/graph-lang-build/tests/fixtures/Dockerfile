# syntax=docker/dockerfile:1.7
ARG GO_VERSION=1.22
ARG BASE=alpine

FROM --platform=$BUILDPLATFORM golang:${GO_VERSION} AS build
ARG TARGETOS TARGETARCH
ENV CGO_ENABLED=0 \
    GOFLAGS="-trimpath -mod=readonly"
WORKDIR /src
COPY go.mod go.sum ./
RUN --mount=type=cache,target=/go/pkg/mod \
    # download modules first
    go mod download
COPY . .
RUN <<EOF
set -eu
FROM not-a-stage
go build -o /out/app ./cmd/app
EOF

FROM ${BASE}:3.19
LABEL org.opencontainers.image.source="https://example.com/app" \
      "com.example.vendor"="ACME Inc" version=1.0
ENV PATH /usr/local/bin:$PATH
COPY --from=build /out/app /usr/local/bin/app
EXPOSE 8080
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/app"]
CMD ["serve", "--port", "8080"]
