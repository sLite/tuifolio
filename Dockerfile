# Release build of the web interface. CSS, JavaScript and the font are
# embedded in the binary, and reqwest carries its own root certificates
# (webpki-roots), so the runtime image needs only glibc.
FROM rust:1.99.1-slim-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked \
 && mkdir -p /out/data \
 && cp target/release/tuifolio /out/

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /out/tuifolio /usr/local/bin/tuifolio
# /data holds store.json and its lock file; owned by the nonroot user so a
# new named volume inherits that ownership.
COPY --from=build --chown=65532:65532 /out/data /data
VOLUME ["/data"]
EXPOSE 3000
ENTRYPOINT ["/usr/local/bin/tuifolio", "--store", "/data/store.json"]
CMD ["web", "--listen", "0.0.0.0"]
