# The rizome CLI, for running `rizome plan|apply|status` against a target from a deploy.
# Runtime matches the build stage's Debian (trixie) so the binary finds the glibc it was linked against.
FROM rust:1.93-slim-trixie AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked && cp target/release/rizome /rizome

FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates git \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /rizome /usr/local/bin/rizome
ENTRYPOINT ["rizome"]
