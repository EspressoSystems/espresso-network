FROM ghcr.io/espressosystems/ubuntu-base:main

ARG TARGETARCH

COPY target/$TARGETARCH/release/api-service /bin/api-service
RUN chmod +x /bin/api-service

ENTRYPOINT ["/bin/api-service"]
