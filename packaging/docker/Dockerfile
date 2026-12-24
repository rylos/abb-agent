# Alpine makes the binary static: it runs on the host's side, without this image's libraries.
FROM rust:1-alpine AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN cargo build --release --locked -p abb-agent

FROM alpine
RUN apk add --no-cache tini
COPY --from=build /src/target/release/abb-agent /usr/libexec/abb-agent
# Runs the agent in the host's mount namespace, as if it were installed there. It is opened before
# entering (3<), because the host does not see the files of this image.
RUN printf '%s\n' '#!/bin/sh' \
      'mkdir -p -m 700 /proc/1/root/run/abb-agent' \
      'exec 3</usr/libexec/abb-agent' \
      'exec nsenter --mount=/proc/1/ns/mnt -- /proc/self/fd/3 "$@"' >/usr/bin/abb-agent \
 && chmod +x /usr/bin/abb-agent
# `docker exec` enters wherever the main process is: tini stays in the container.
ENTRYPOINT ["tini", "-s", "--"]
# state.json exists once the machine is paired.
CMD ["sh", "-c", "until [ -e /proc/1/root/var/lib/abb-agent/state.json ]; do sleep 2; done; \
                  exec nice -n 10 ionice -c 2 -n 7 abb-agent daemon"]
