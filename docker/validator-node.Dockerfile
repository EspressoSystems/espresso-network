FROM ghcr.io/espressosystems/ubuntu-base:main

ARG TARGETARCH

COPY target/$TARGETARCH/release/validator-node /bin/validator-node
RUN chmod +x /bin/validator-node

ENTRYPOINT ["/bin/validator-node"]
