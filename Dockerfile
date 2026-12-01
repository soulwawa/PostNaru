# syntax=docker/dockerfile:1
FROM rust:1-bookworm@sha256:e6f2cff35d0f309acf8433b4f05878ed77092602c5065cc81801177da0bb3a9c AS tooling
RUN rustup component add rustfmt clippy
WORKDIR /work

FROM tooling AS check-dependencies
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && touch src/lib.rs && cargo fetch --locked

FROM check-dependencies AS checks
COPY src ./src
COPY tests ./tests
COPY config.example.toml ./
RUN --network=none --mount=type=cache,id=postnaru-check-target,target=/work/target \
    rustc --version && cargo --version && cargo fmt --check && \
    cargo clippy --offline --locked --all-targets -- -D warnings && cargo test --offline --locked

FROM tooling AS build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,id=postnaru-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=postnaru-release-target,target=/work/target \
    cargo build --release --locked && mkdir /out && cp target/release/postnaru /out/postnaru

FROM build AS test-build
COPY tests ./tests
RUN --mount=type=cache,id=postnaru-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=postnaru-release-target,target=/work/target <<'BUILD'
set -eu
cargo test --release --locked --test container --no-run --message-format=json > /out/artifacts.json
python3 - <<'PY'
import json
import shutil
with open("/out/artifacts.json") as records:
    [executable] = [r["executable"] for r in map(json.loads, records)
                    if r.get("executable") and r["target"]["name"] == "container"]
shutil.copy2(executable, "/out/container-tests")
PY
BUILD

FROM debian:bookworm-slim@sha256:734a72b3d6142a71993b4bc580ca01d8ca687f77a2c422d96a961d3376b179bc AS app
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libssl3 && \
    rm -rf /var/lib/apt/lists/* && \
    groupadd --gid 10001 postnaru && useradd --uid 10001 --gid 10001 --no-create-home postnaru && \
    install -d -m 0700 -o 10001 -g 10001 /state
COPY --from=build /out/postnaru /usr/local/bin/postnaru
COPY --chmod=0644 config.example.toml /etc/postnaru/config.toml
COPY --chmod=0644 THIRD_PARTY_NOTICES.txt LICENSE /usr/share/doc/postnaru/
RUN chmod 0755 /etc/postnaru /usr/share/doc/postnaru
USER 10001:10001
VOLUME ["/state"]
# SQLite may spill a statement journal to disk when a large queue is rescheduled.
ENV SQLITE_TMPDIR=/state
ENTRYPOINT ["postnaru"]
CMD ["run", "--human"]
HEALTHCHECK --interval=60s --timeout=10s --start-period=120s --retries=3 CMD ["postnaru", "health"]

FROM app AS integration
COPY --from=test-build /out/container-tests /usr/local/bin/container-tests
ENTRYPOINT ["container-tests"]
HEALTHCHECK NONE

FROM app AS runtime
