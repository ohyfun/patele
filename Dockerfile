# syntax=docker/dockerfile:1
#
# patele — single-binary Pi / Pi-Bolt gateway + web console.
# Build the SPA in a Node stage, compile the Rust binary against the prebuilt
# dist, then ship a slim runtime with Node (so mounted Pi / Pi-Bolt CLIs work).

FROM node:22-bookworm-slim AS web
WORKDIR /src/crates/patele-web/web
COPY crates/patele-web/web/package.json crates/patele-web/web/package-lock.json ./
RUN npm install --no-audit --no-fund --include=optional
COPY crates/patele-web/web/ ./
RUN npm run build

FROM rust:1-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
COPY --from=web /src/crates/patele-web/web/dist ./crates/patele-web/web/dist
ENV PATELE_WEB_PREBUILT=1
RUN cargo build --release --locked --bin patele

FROM node:22-bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git curl openssh-client procps \
    && rm -rf /var/lib/apt/lists/*
RUN useradd --create-home --uid 1000 --shell /bin/bash patele
COPY --from=builder /src/target/release/patele /usr/local/bin/patele
RUN mkdir -p /home/patele/.patele /home/patele/.pi /home/patele/projects /home/patele/workspace \
    && chown -R patele:patele /home/patele
USER patele
WORKDIR /home/patele
ENV HOME=/home/patele \
    PATELE_HOME=/home/patele/.patele \
    PI_CODING_AGENT_DIR=/home/patele/.pi/agent \
    PATELE_PROJECTS_ROOT=/home/patele/projects \
    PATELE_WORKSPACE_DIR=/home/patele/workspace
VOLUME ["/home/patele/.patele", "/home/patele/.pi", "/home/patele/projects", "/home/patele/workspace"]
EXPOSE 7331
ENTRYPOINT ["patele", "internal", "daemon-run"]
CMD ["--no-imd", "--web-bind", "0.0.0.0:7331"]
