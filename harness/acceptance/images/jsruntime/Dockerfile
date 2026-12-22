# Node 24 on musl; the digest pins a multi-architecture index, so linux/arm64
# and linux/amd64 both resolve. --allow-natives-syntax is what lets the image
# assert that V8's optimizing compiler really fired.
FROM docker.io/library/node:24-alpine@sha256:deb5d6677935319519001805859a80efb24b45a7e9e291f574809f3b938eba6f
# The guest unpacks the image into its own RAM, and nothing here installs
# packages.
RUN rm -rf /usr/local/lib/node_modules/npm /usr/local/bin/npm /usr/local/bin/npx /opt/yarn-*
COPY jsruntime.js /jsruntime.js
ENTRYPOINT ["node", "--allow-natives-syntax", "/jsruntime.js"]
