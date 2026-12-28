# `ship-go`'s two ends of the SHIP Pairing Service, from its own examples, unchanged:
#
#   listener   devA, the household device that is asked for its trust
#   announcer  devZ, the control unit that asks
#
# Pinned, so that a failure is a change on this side.
FROM golang:1.25-alpine AS build
ARG SHIP_GO_REV=5440c6a5828593ad07849640816bc57b0b5663aa
RUN apk add --no-cache git
WORKDIR /src
RUN git clone --quiet https://github.com/enbility/ship-go . \
 && git checkout --quiet "${SHIP_GO_REV}"
ENV CGO_ENABLED=0
RUN go build -o /out/listener ./examples/pairing-listener \
 && go build -o /out/announcer ./examples/pairing-announcer

FROM alpine:3.20
COPY --from=build /out/ /usr/local/bin/
