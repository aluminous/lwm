# not debian: with an arm64 debian cached, the legacy builder ignores --platform
FROM amd64/debian:stable-slim
RUN apt-get update -qq && apt-get install -y -qq gcc libc6-dev > /dev/null
