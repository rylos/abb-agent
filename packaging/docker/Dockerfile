# abb-agent in a container, built from the checked-out tree: see "Docker" in the README.

FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN cargo build --release --locked -p abb-agent

# The same Debian release as the build stage: the binary needs its glibc or a newer one.
FROM debian:trixie-slim
# btrfs-progs: `btrfs`, with which the agent looks up what uses a block that fails verification.
# Hooks, only_if and the console's scripts run in this container: add the programs they need
# (curl and iproute2 for the examples in abb-agent.toml).
RUN apt-get update \
 && apt-get install -y --no-install-recommends btrfs-progs \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/abb-agent /usr/bin/abb-agent
COPY packaging/docker/start.sh /usr/local/bin/start
# Tells the agent that it runs in a container.
ENV ABB_AGENT_CONTAINER=1
CMD ["start"]
