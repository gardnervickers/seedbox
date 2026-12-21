# LuaJIT 2.1 on musl; the digest pins a multi-architecture index, so linux/arm64
# and linux/amd64 both resolve, and the pinned package is the same LuaJIT build
# on both (OpenResty's 2.1 branch, with the JIT compiler and the FFI enabled).
FROM docker.io/library/alpine:3.22@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f
RUN apk add --no-cache luajit=2.1_p20240815-r1
COPY luaruntime.lua /luaruntime.lua
ENTRYPOINT ["luajit", "/luaruntime.lua"]
