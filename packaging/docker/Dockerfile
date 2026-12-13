# No build stage and no base image: FROM scratch has no digest to pin and
# nothing to patch. CI assembles dist/ from the musl release builds
# (dist/amd64/rupsd, dist/arm64/rupsd) and a CA bundle (dist/ca-certificates.crt).
# The image holds the binary, the CA bundle and an empty /var/lib/rupsd owned
# by the default user (so a fresh named volume mounted there is writable); CI
# creates dist/state/ empty and scripts/ci/check-image.sh checks the tree.
FROM scratch
ARG TARGETARCH
LABEL org.opencontainers.image.title="rupsd" \
      org.opencontainers.image.description="UPS monitoring daemon" \
      org.opencontainers.image.source="https://github.com/jkaberg/rupsd" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"
COPY dist/${TARGETARCH}/rupsd /rupsd
COPY dist/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --chown=970:970 dist/state/ /var/lib/rupsd/
ENV SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt
# An unprivileged default only. compose.yaml runs the container as the
# host's rupsd user (RUPSD_UID:RUPSD_GID) with the host's state dir.
USER 970:970
# Each check is an exec into the container: runc's setup alone costs about
# 40 ms of CPU, several times what the daemon uses in 30 s. Every 5 min is
# plenty for a status, and start-interval keeps startup checked every 5 s.
HEALTHCHECK --interval=5m --timeout=5s --retries=3 --start-period=1m --start-interval=5s CMD ["/rupsd", "status"]
ENTRYPOINT ["/rupsd", "daemon"]
