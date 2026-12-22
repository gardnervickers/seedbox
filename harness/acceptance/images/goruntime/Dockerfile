# Go 1.25 on musl, built for the host architecture the guest runs; the digests
# pin multi-architecture indexes, so linux/arm64 and linux/amd64 both resolve.
FROM docker.io/library/golang:1.25-alpine@sha256:1ae0735f00daffa3aaf1363a5184c0d2dc55c78e3db4ec70241cdac97bf84b59 AS build
RUN apk add --no-cache build-base
WORKDIR /src
COPY go.mod main.go cgo.go nocgo.go ./
# cgoThreads needs real pthreads calling back into Go, so cgo stays enabled.
ENV CGO_ENABLED=1 GOTOOLCHAIN=local GOFLAGS=-trimpath
RUN go vet ./... && go build -o /out/goruntime .

FROM docker.io/library/alpine:3.22@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f
COPY --from=build /out/goruntime /goruntime
ENTRYPOINT ["/goruntime"]
