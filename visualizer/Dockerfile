FROM ghcr.io/blockscout/services-base:latest as chef

FROM chef AS plan
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY --from=plan /app/recipe.json recipe.json
# Build dependencies - this is the caching Docker layer!
RUN cargo chef cook --release --recipe-path recipe.json
# Include proto common definitions (will be used in a `build-contexts` section)
COPY --from=proto . /proto
# Build application
COPY . .
RUN cargo build --release

FROM node:22-bookworm-slim
WORKDIR /usr/src/

# Keep sol2uml in sync with .github/workflows/visualizer.yml.
# Only SVG is rendered, which needs no browser: puppeteer is loaded by sol2uml
# but launches Chromium solely for PNG output, so skip its browser download.
RUN PUPPETEER_SKIP_DOWNLOAD=true npm install -g sol2uml@2.5.26 \
    && npm cache clean --force

COPY --from=build /app/target/release/visualizer-server ./

# The `node` user ships with the base image.
USER node
ENTRYPOINT ["./visualizer-server"]
