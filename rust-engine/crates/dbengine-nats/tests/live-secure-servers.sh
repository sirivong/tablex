#!/usr/bin/env bash
# Starts the NATS servers the app's sign-in tests (`live_verify_nats_signs_in_*`) run against, each with JetStream, as containers
# named `tablex-live-nats-<kind>` on 127.0.0.1, and prints the environment the tests read. `live-secure-servers.sh stop` removes them
# and what the script wrote.
#
#   pass 63110 (user and password)   token 63111   nkey 63112   creds 63113 (operator mode, a user of a JWT account)
#   tls 63114 (user and password over TLS)   mtls 63115 (a client certificate is required)
#
# The certificates (a CA, a server certificate for `localhost`, a client certificate), the NKey and the credentials file are made
# here, under `tablex-live-nats/` of $TABLEX_NATS_TLS_DIR (default ~/tablex-nats-tls): only that folder is ever removed. Needs
# docker, openssl and the `nats:2` and `natsio/nats-box` images.
set -euo pipefail
dir="${TABLEX_NATS_TLS_DIR:-$HOME/tablex-nats-tls}/tablex-live-nats"
kinds=(pass token nkey creds tls mtls)
stop() {
  for name in "${kinds[@]}" box; do docker rm -f "tablex-live-nats-$name" >/dev/null 2>&1 || true; done
  rm -rf "$dir"
}
stop
[[ "${1:-}" == stop ]] && exit 0
mkdir -p "$dir"; cd "$dir"

openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 30 -subj "/CN=tablex nats test CA" 2>/dev/null
for name in server client; do
  openssl req -newkey rsa:2048 -nodes -keyout "$name.key" -out "$name.csr" -subj "/CN=localhost" 2>/dev/null
  printf 'subjectAltName=DNS:localhost\n' > san.ext
  openssl x509 -req -in "$name.csr" -CA ca.pem -CAkey ca.key -CAcreateserial -out "$name.pem" -days 30 -extfile san.ext 2>/dev/null
done

docker run -d --name tablex-live-nats-box --network host -v "$dir:/certs" natsio/nats-box sleep infinity >/dev/null
box() { docker exec tablex-live-nats-box "$@"; }
box nk -gen user > nkey.seed
box nk -inkey /certs/nkey.seed -pubout > nkey.pub
# Operator mode: an account with JetStream and one user of it, whose credentials file is `user.creds`.
box sh -c 'export XDG_DATA_HOME=/tmp/nsc XDG_CONFIG_HOME=/tmp/nsc; {
  nsc add operator tablex --sys && nsc add account live && nsc edit account live --js-mem-storage -1 --js-disk-storage -1 --js-streams -1 --js-consumer -1 &&
  nsc add user --account live alice && nsc generate creds --account live --name alice > /certs/user.creds &&
  nsc generate config --mem-resolver --config-file /certs/operator.conf --force; } >/tmp/nsc.log 2>&1 || { cat /tmp/nsc.log >&2; exit 1; }'

js='jetstream { store_dir: "/tmp/js" }'
printf 'port: 4222\n%s\nauthorization { users: [ { nkey: "%s" } ] }\n' "$js" "$(tr -d '[:space:]' < nkey.pub)" > nkey.conf
printf 'port: 4222\n%s\ninclude "operator.conf"\n' "$js" > creds.conf
tls='cert_file: "/certs/server.pem", key_file: "/certs/server.key", ca_file: "/certs/ca.pem"'
printf 'port: 4222\n%s\ntls { %s }\nauthorization { user: "alice", password: "s3cret" }\n' "$js" "$tls" > tls.conf
printf 'port: 4222\n%s\ntls { %s, verify: true }\n' "$js" "$tls" > mtls.conf
box chmod -R a+rX /certs

run() { local kind=$1 port=$2; shift 2; docker run -d --name "tablex-live-nats-$kind" -p "127.0.0.1:$port:4222" -v "$dir:/certs:ro" nats:2 "$@" >/dev/null; }
run pass 63110 -js --user alice --pass s3cret
run token 63111 -js --auth tok3n
run nkey 63112 -c /certs/nkey.conf
run creds 63113 -c /certs/creds.conf
run tls 63114 -c /certs/tls.conf
run mtls 63115 -c /certs/mtls.conf
sleep 2
for kind in "${kinds[@]}"; do
  docker logs "tablex-live-nats-$kind" 2>&1 | grep -q "Server is ready" || { docker logs "tablex-live-nats-$kind" >&2; exit 1; }
done
echo "export TABLEX_TEST_NATS_SECURE_DIR=$dir TABLEX_TEST_NATS_BOX=tablex-live-nats-box"
