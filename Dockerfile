# Static (musl) build of slimdump in a `scratch` image that holds only the
# binary and an empty /tmp.
FROM rust:1.100-alpine3.24 AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked \
    && mkdir -p /out/tmp \
    && cp target/release/slimdump /out/slimdump

FROM scratch
# SQLite writes temporary files (large sorts, e.g. a `where` with ORDER BY) to
# /tmp, or else the working directory, which is not writable with `--user`.
COPY --from=build --chmod=1777 /out/tmp /tmp
COPY --from=build /out/slimdump /slimdump
ENTRYPOINT ["/slimdump"]
