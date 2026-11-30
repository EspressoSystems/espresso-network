FROM ghcr.io/espressosystems/ubuntu-base:main

ARG TARGETARCH

COPY target/$TARGETARCH/release/consensus-node /bin/consensus-node
RUN chmod +x /bin/consensus-node

ENTRYPOINT ["/bin/consensus-node"]
