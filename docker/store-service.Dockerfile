FROM ghcr.io/espressosystems/ubuntu-base:main

ARG TARGETARCH

COPY target/$TARGETARCH/release/store-service /bin/store-service
RUN chmod +x /bin/store-service

ENTRYPOINT ["/bin/store-service"]
