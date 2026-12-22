#!/usr/bin/env bash
# Starts the two brokers the live tests (`tests/live.rs`) run against, as containers named `tablex-live-kafka-plain` (127.0.0.1:64000)
# and `tablex-live-kafka-secure` (SASL_SSL on 127.0.0.1:64011, SSL with a required client certificate on 127.0.0.1:64012), and
# prints the environment the tests read. `live-brokers.sh stop` removes them and the certificates.
#
# The plain broker closes a connection that is idle for 10 seconds, so the tests meet that. The certificates are made here (a CA, a
# server certificate that names `localhost` only, a client certificate) under `tablex-live-kafka/` of $TABLEX_KAFKA_TLS_DIR
# (default ~/tablex-kafka-tls): only that folder, which the script makes, is ever removed. Needs docker, openssl and the
# `apache/kafka:4.0.0` image.
set -euo pipefail
dir="${TABLEX_KAFKA_TLS_DIR:-$HOME/tablex-kafka-tls}/tablex-live-kafka"
if [[ "${1:-}" == stop ]]; then
  docker rm -f tablex-live-kafka-plain tablex-live-kafka-secure >/dev/null 2>&1 || true
  rm -rf "$dir"
  exit 0
fi
image=apache/kafka:4.0.0
heap='-Xmx512m -Xms256m'

docker rm -f tablex-live-kafka-plain tablex-live-kafka-secure >/dev/null 2>&1 || true
docker run -d --name tablex-live-kafka-plain -p 127.0.0.1:64000:9092 \
  -e KAFKA_NODE_ID=1 -e KAFKA_PROCESS_ROLES=broker,controller \
  -e KAFKA_LISTENERS=PLAINTEXT://:9092,CONTROLLER://:9093,INTERNAL://:9094 \
  -e KAFKA_ADVERTISED_LISTENERS=PLAINTEXT://127.0.0.1:64000,INTERNAL://localhost:9094 \
  -e KAFKA_CONTROLLER_LISTENER_NAMES=CONTROLLER -e KAFKA_INTER_BROKER_LISTENER_NAME=PLAINTEXT \
  -e KAFKA_LISTENER_SECURITY_PROTOCOL_MAP=CONTROLLER:PLAINTEXT,PLAINTEXT:PLAINTEXT,INTERNAL:PLAINTEXT \
  -e KAFKA_CONTROLLER_QUORUM_VOTERS=1@localhost:9093 \
  -e KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR=1 -e KAFKA_TRANSACTION_STATE_LOG_REPLICATION_FACTOR=1 \
  -e KAFKA_TRANSACTION_STATE_LOG_MIN_ISR=1 -e KAFKA_GROUP_INITIAL_REBALANCE_DELAY_MS=0 \
  -e KAFKA_CONNECTIONS_MAX_IDLE_MS=10000 \
  -e KAFKA_HEAP_OPTS="$heap" "$image" >/dev/null

rm -rf "$dir"; mkdir -p "$dir/config" "$dir/certs"; cd "$dir/certs"
openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 30 -subj "/CN=tablex kafka test CA" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -keyout server.key -out server.csr -subj "/CN=localhost" 2>/dev/null
printf 'subjectAltName=DNS:localhost\n' > san.ext
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out server.crt -days 30 -extfile san.ext 2>/dev/null
openssl pkcs8 -topk8 -nocrypt -in server.key -out server.pk8
cat server.pk8 server.crt > server.pem
openssl req -newkey rsa:2048 -nodes -keyout client.key.rsa -out client.csr -subj "/CN=tablex-client" 2>/dev/null
openssl pkcs8 -topk8 -nocrypt -in client.key.rsa -out client.key
openssl x509 -req -in client.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out client.pem -days 30 2>/dev/null
chmod 644 ./*
cat > "$dir/config/server.properties" <<'P'
process.roles=broker,controller
node.id=1
controller.quorum.voters=1@localhost:9093
listeners=SASL_SSL://:9094,SSL://:9095,PLAINTEXT://:9092,CONTROLLER://:9093
advertised.listeners=SASL_SSL://localhost:64011,SSL://localhost:64012,PLAINTEXT://localhost:9092
controller.listener.names=CONTROLLER
inter.broker.listener.name=PLAINTEXT
listener.security.protocol.map=CONTROLLER:PLAINTEXT,PLAINTEXT:PLAINTEXT,SASL_SSL:SASL_SSL,SSL:SSL
sasl.enabled.mechanisms=PLAIN,SCRAM-SHA-256,SCRAM-SHA-512
listener.name.sasl_ssl.plain.sasl.jaas.config=org.apache.kafka.common.security.plain.PlainLoginModule required user_alice="alice-secret";
listener.name.sasl_ssl.scram-sha-256.sasl.jaas.config=org.apache.kafka.common.security.scram.ScramLoginModule required;
listener.name.sasl_ssl.scram-sha-512.sasl.jaas.config=org.apache.kafka.common.security.scram.ScramLoginModule required;
ssl.keystore.type=PEM
ssl.keystore.location=/mnt/certs/server.pem
ssl.truststore.type=PEM
ssl.truststore.location=/mnt/certs/ca.pem
listener.name.ssl.ssl.client.auth=required
offsets.topic.replication.factor=1
transaction.state.log.replication.factor=1
transaction.state.log.min.isr=1
group.initial.rebalance.delay.ms=0
log.dirs=/tmp/kraft-combined-logs
P
chmod 644 "$dir/config/server.properties"
docker run -d --name tablex-live-kafka-secure -p 127.0.0.1:64011:9094 -p 127.0.0.1:64012:9095 \
  -e KAFKA_HEAP_OPTS="$heap" -v "$dir/config:/mnt/shared/config" -v "$dir/certs:/mnt/certs:ro" "$image" >/dev/null
sleep 20
for mechanism in SCRAM-SHA-256 SCRAM-SHA-512; do
  docker exec tablex-live-kafka-secure /opt/kafka/bin/kafka-configs.sh --bootstrap-server localhost:9092 --alter \
    --add-config "$mechanism=[password=alice-secret]" --entity-type users --entity-name alice >/dev/null
done
echo "export TABLEX_KAFKA_URL=kafka://127.0.0.1:64000 TABLEX_KAFKA_CONTAINER=tablex-live-kafka-plain TABLEX_KAFKA_CERTS=$dir/certs"
