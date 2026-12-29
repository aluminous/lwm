#!/bin/sh
# Check the x86 emulation of the machine that DOCKER_HOST points to:
#   eval "$(lwm env)"; image/fex/test/run.sh    (or, without a docker CLI: lwm shell -- $PWD/image/fex/test/run.sh)
# Every line should start with OK. Takes about a minute.
cd "$(dirname "$0")" || exit 1
docker build -q --platform linux/amd64 -t lwm-fex-test - < Dockerfile > /dev/null || exit 1
rc=0
for t in mappings signals code-changes; do
  docker run --rm -i --platform linux/amd64 lwm-fex-test sh -c \
    'gcc -x c -O1 -w -no-pie -pthread -o /t - && /t' < $t.c || { echo "BAD $t: exit status $?"; rc=1; }
done
exit $rc
