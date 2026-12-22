# JDK 25 (Temurin 25.0.5), the runtime the JIT-activity floors in Driver.java
# were calibrated on; the digests pin multi-architecture indexes, so linux/arm64
# and linux/amd64 both resolve. The guest unpacks the image into its own RAM, so
# the scenarios run on a linked runtime holding only the modules they need
# (java.instrument for Redefine's agent, jdk.jfr for JfrNpe) rather than on the
# whole JDK.
FROM docker.io/library/eclipse-temurin:25-jdk@sha256:a3004be8af9de358fb952d3535a3c3475d16d32430b9dff29f91a6fb8f9c8677 AS build
WORKDIR /src
COPY JitStress.java Driver.java manifest.txt ./
RUN mkdir -p classes /out \
 && javac -Xlint:all -d classes JitStress.java Driver.java \
 && jar --create --file /out/jitstress.jar --manifest manifest.txt -C classes . \
 && jlink --add-modules java.base,java.instrument,jdk.jfr,java.management \
      --no-man-pages --no-header-files --generate-cds-archive --output /out/java

FROM docker.io/library/ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd
COPY --from=build /out/java /opt/java
COPY --from=build /out/jitstress.jar /jitstress.jar
ENTRYPOINT ["/opt/java/bin/java", "-cp", "/jitstress.jar", "Driver"]
