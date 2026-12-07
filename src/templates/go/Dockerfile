FROM golang:1.27-alpine

RUN apk add --no-cache bash curl git wget

# Air for hot-reload in development. The image pins GOTOOLCHAIN=local, so a
# release of Air that asks for a newer Go than this image has would fail the
# build; `auto` lets Go fetch that toolchain for this one install instead.
RUN GOTOOLCHAIN=auto go install github.com/air-verse/air@latest

WORKDIR /app

COPY docker-entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod +x /usr/local/bin/entrypoint.sh

ENTRYPOINT ["entrypoint.sh"]
CMD ["air"]
