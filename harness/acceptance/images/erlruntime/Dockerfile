# Erlang/OTP 28 on musl; the digest pins a multi-architecture index, so
# linux/arm64 and linux/amd64 both resolve, and the only emulator this image
# carries is the BEAM JIT flavour on both (asserted in the run).
FROM docker.io/library/erlang:28-alpine@sha256:c29ef589da7b6202f395ce7b05037dde890911f4b17c3f0b16aa81b3963a1140
WORKDIR /app
COPY erlruntime.erl fzhot.erl ./
# The two versions of fzhot live outside the code path, so only an explicit
# code:load_binary/3 brings one in.
RUN erlc -o /app erlruntime.erl \
 && mkdir -p /app/hot/v1 /app/hot/v2 \
 && erlc -o /app/hot/v1 fzhot.erl \
 && erlc -DV2 -o /app/hot/v2 fzhot.erl \
 && rm /app/erlruntime.erl /app/fzhot.erl
ENTRYPOINT ["erl", "-noshell", "-noinput", "-pa", "/app", "-run", "erlruntime", "main"]
