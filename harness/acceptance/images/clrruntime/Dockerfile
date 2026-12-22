# .NET 10 on musl, built for the architecture the guest runs; the digests pin
# multi-architecture indexes, so linux/arm64 and linux/amd64 both resolve. The
# SDK stage publishes framework-dependent IL with no ReadyToRun images of its
# own, so the probe's code starts at tier 0 under the shared runtime below.
FROM mcr.microsoft.com/dotnet/sdk:10.0-alpine@sha256:044eb0d119adb0b9f8a2a9ad039742d61aa70ff17a8e9d67648464250da0193e AS build
RUN apk add --no-cache build-base
WORKDIR /src
COPY clrruntime.csproj NuGet.Config Program.cs clrfz.c ./
# The restore is offline, out of the pinned SDK's own framework packs: the
# cleared package sources in NuGet.Config leave no feed to reach.
ENV DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1
RUN dotnet publish clrruntime.csproj -c Release --self-contained false \
      -p:RestoreConfigFile=/src/NuGet.Config -o /out --verbosity quiet \
 && cc -shared -fPIC -O2 -ffp-contract=off -Wall -Wextra -Werror \
      -o /out/libclrfz.so clrfz.c -lpthread

FROM mcr.microsoft.com/dotnet/runtime:10.0-alpine@sha256:38a23567ebfee147f276c2bca135aaef63899ac076bfd304222803bbcba5f896
# The guest unpacks the image into its own RAM, so only the published output
# travels: IL, its runtime configuration, the app host and the native helper.
COPY --from=build /out /app
# Call counting normally waits for 100 ms of quiet before it starts, so that
# startup is not slowed by promoting methods that only run once. That delay is a
# wall-clock heuristic: leaving it on would let host timing decide how many
# methods this run promotes. At zero, promotion depends on the call counts the
# program itself produces.
ENV DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 DOTNET_TC_CallCountingDelayMs=0
ENTRYPOINT ["/app/clrruntime"]
