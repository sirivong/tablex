//! A broker of the tests: each request gets what the test says, so what a real broker does rarely (a hostile count, a connection it
//! closed, a reply that never comes) happens on demand.

use bytes::{Buf, BufMut, Bytes, BytesMut};
use kafka_protocol::messages::api_versions_response::ApiVersion;
use kafka_protocol::messages::metadata_response::{MetadataResponseBroker, MetadataResponsePartition, MetadataResponseTopic};
use kafka_protocol::messages::{ApiKey, ApiVersionsResponse, BrokerId, MetadataResponse, RequestHeader, TopicName};
use kafka_protocol::protocol::{Decodable, Encodable, Request, StrBytes};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

pub(crate) struct Seen {
    /// Which connection the request came on, the first is 0.
    pub conn: usize,
    pub api: ApiKey,
    pub version: i16,
    pub correlation: i32,
    /// The request after its size, header included.
    frame: Bytes,
}

impl Seen {
    pub(crate) fn request<R: Request + Decodable>(&self) -> R {
        let mut frame = self.frame.clone();
        RequestHeader::decode(&mut frame, R::header_version(self.version)).expect("a request header");
        R::decode(&mut frame, self.version).expect("a request")
    }
}

pub(crate) enum Answer {
    /// The body of the reply; the header is added.
    Reply(BytesMut),
    /// The broker closes the connection instead of answering.
    Close,
    /// The broker answers, then closes the connection: what it does to one that stays idle.
    ReplyThenClose(BytesMut),
    /// Nothing comes, and the connection stays.
    Silence,
    /// Bytes of a reply that never ends, one every few milliseconds.
    Trickle,
}

pub(crate) struct Fake {
    pub port: u16,
    /// `(connection, api)` of every request, in the order they came.
    seen: Arc<Mutex<Vec<(usize, ApiKey)>>>,
}

impl Fake {
    pub(crate) fn seen(&self) -> Vec<(usize, ApiKey)> {
        self.seen.lock().unwrap().clone()
    }

    pub(crate) fn count(&self, api: ApiKey) -> usize {
        self.seen().iter().filter(|(_, seen)| *seen == api).count()
    }
}

pub(crate) fn reply(message: &impl Encodable, version: i16) -> Answer {
    Answer::Reply(body(message, version))
}

pub(crate) fn body(message: &impl Encodable, version: i16) -> BytesMut {
    let mut out = BytesMut::new();
    message.encode(&mut out, version).expect("the reply encodes");
    out
}

/// A broker that offers every API the client speaks.
pub(crate) fn api_versions(version: i16) -> BytesMut {
    let keys = (0..80)
        .filter_map(|key| ApiKey::try_from(key).ok())
        .map(|key| ApiVersion::default().with_api_key(key as i16).with_min_version(0).with_max_version(match key {
            ApiKey::ApiVersions => 3,
            _ => 30,
        }))
        .collect();
    body(&ApiVersionsResponse::default().with_api_keys(keys), version)
}

pub(crate) fn name(text: &str) -> StrBytes {
    StrBytes::from_string(text.to_owned())
}

/// One broker (id 1, also the controller) at `port`, holding topic `t` with one partition.
pub(crate) fn metadata(port: u16, version: i16) -> BytesMut {
    let broker = MetadataResponseBroker::default().with_node_id(BrokerId(1)).with_host(name("127.0.0.1")).with_port(i32::from(port));
    let partition = MetadataResponsePartition::default().with_partition_index(0).with_leader_id(BrokerId(1));
    let topic = MetadataResponseTopic::default().with_name(Some(TopicName(name("t")))).with_partitions(vec![partition]);
    body(&MetadataResponse::default().with_brokers(vec![broker]).with_controller_id(BrokerId(1)).with_topics(vec![topic]), version)
}

fn read_request(stream: &mut TcpStream) -> Option<Bytes> {
    let mut size = [0u8; 4];
    stream.read_exact(&mut size).ok()?;
    let mut body = vec![0; u32::from_be_bytes(size) as usize];
    stream.read_exact(&mut body).ok()?;
    Some(Bytes::from(body))
}

fn send(stream: &mut TcpStream, seen: &Seen, body: &[u8]) -> Option<()> {
    let mut frame = BytesMut::new();
    let header = seen.api.response_header_version(seen.version);
    frame.put_i32(i32::try_from(body.len() + 4 + usize::from(header >= 1)).ok()?);
    frame.put_i32(seen.correlation);
    if header >= 1 {
        frame.put_u8(0);
    }
    frame.extend_from_slice(body);
    stream.write_all(&frame).ok()
}

/// Serves `handler` on a local port. `port` is given to the handler for the metadata it answers with.
pub(crate) fn serve(handler: impl Fn(&Seen, u16) -> Answer + Send + Sync + 'static) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a local port");
    let port = listener.local_addr().expect("its address").port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (log, handler) = (Arc::clone(&seen), Arc::new(handler));
    std::thread::spawn(move || {
        for (conn, stream) in listener.incoming().enumerate() {
            let Ok(mut stream) = stream else { break };
            let (log, handler) = (Arc::clone(&log), Arc::clone(&handler));
            std::thread::spawn(move || {
                while let Some(frame) = read_request(&mut stream) {
                    let mut head = frame.clone();
                    let (key, version, correlation) = (head.get_i16(), head.get_i16(), head.get_i32());
                    let asked = Seen { conn, api: ApiKey::try_from(key).expect("an API key"), version, correlation, frame };
                    log.lock().unwrap().push((conn, asked.api));
                    match handler(&asked, port) {
                        Answer::Reply(body) => {
                            if send(&mut stream, &asked, &body).is_none() {
                                break;
                            }
                        }
                        Answer::ReplyThenClose(body) => {
                            send(&mut stream, &asked, &body);
                            break;
                        }
                        Answer::Close => break,
                        Answer::Silence => {}
                        Answer::Trickle => {
                            if stream.write_all(&1_000_000i32.to_be_bytes()).is_err() {
                                break;
                            }
                            while stream.write_all(&[0]).is_ok() {
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                            break;
                        }
                    }
                }
            });
        }
    });
    Fake { port, seen }
}
