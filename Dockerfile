# Packs an already built static program; it does not compile. The release workflow puts the released
# programs at dist/amd64/crabwire and dist/arm64/crabwire. docs/RELEASING.md shows a local build.

# A directory for the volume that the unprivileged user can write to.
FROM --platform=$BUILDPLATFORM busybox:stable-musl@sha256:3c6ae8008e2c2eedd141725c30b20d9c36b026eb796688f88205845ef17aa213 AS files
RUN mkdir /data

# Root certificates, a user and nothing else: no shell and no package manager.
FROM gcr.io/distroless/static-debian13:nonroot@sha256:8ce6dd87e9823c5b48dcfb2c8604714ccb351ce59607327bcc4957448da279b5
ARG TARGETARCH
ARG REVISION=
ARG BUILD_DATE=
LABEL org.opencontainers.image.title="crabwire" \
      org.opencontainers.image.source="https://github.com/SASUKE40/crabwire" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.revision="$REVISION" \
      org.opencontainers.image.created="$BUILD_DATE"
COPY --chmod=0755 dist/${TARGETARCH}/crabwire /usr/local/bin/crabwire
COPY --from=files --chown=65532:65532 --chmod=0700 /data /data

# CRABWIRE_DEPLOY_PLATFORM makes the server create and keep an owner key in /data, which "login-link" and "status" use.
# CRABWIRE_COMPOSE_ORIGIN is the address on the computer that runs the container. It is the main one only until there is
# another: CRABWIRE_PUBLIC_URL, a public_url in the configuration, or what a hosting platform tells.
ENV PATH=/usr/local/bin \
    PORT=8870 \
    CRABWIRE_COMPOSE_ORIGIN=http://localhost:8870 \
    CRABWIRE_DATA_DIR=/data \
    CRABWIRE_DEPLOY_PLATFORM=compose \
    CRABWIRE_REVISION=$REVISION \
    BUILD_DATE=$BUILD_DATE

USER 65532:65532
WORKDIR /data
VOLUME /data
EXPOSE 8870
HEALTHCHECK --interval=60s --timeout=10s --start-period=30s --start-interval=2s CMD ["crabwire", "status"]
ENTRYPOINT ["crabwire"]
CMD ["serve", "--host", "0.0.0.0"]
