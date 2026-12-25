# syntax=docker/dockerfile:1
#
# Packs an already built static program; it does not compile. The release workflow puts the released
# programs at dist/amd64/crabwire and dist/arm64/crabwire. docs/RELEASING.md shows a local build.

# A directory for the volume that the unprivileged user can write to.
FROM --platform=$BUILDPLATFORM busybox:stable-musl AS files
RUN mkdir /data

# Root certificates, a user and nothing else: no shell and no package manager.
FROM gcr.io/distroless/static-debian13:nonroot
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
# PUBLIC_URL is the weakest setting of the address: CRABWIRE_PUBLIC_URL or a public_url in the configuration replaces it.
ENV PATH=/usr/local/bin \
    PORT=8870 \
    PUBLIC_URL=http://localhost:8870 \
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
