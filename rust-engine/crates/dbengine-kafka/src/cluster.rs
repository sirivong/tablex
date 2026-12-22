//! The cluster as a client sees it: the bootstrap servers, the brokers the metadata names, one
//! connection to each as it is needed, and the requests of the browser and the admin tools routed
//! to the broker that answers them (a partition's leader, a group's coordinator, any broker).
//!
//! Nothing here keeps a thread or a timer: the owner calls it, under the connection's lock.

use crate::config::Config;
use crate::records::{self, Message};
use crate::wire::{cancelled, check, check_change, check_produce, mutates, outcome_unknown, Conn, Control};
use bytes::Bytes;
use engine_driver_kit::BackendError;
use kafka_protocol::messages::{
    ApiKey, BrokerId, CreatePartitionsRequest, CreateTopicsRequest, DeleteGroupsRequest, DeleteTopicsRequest,
    ConsumerGroupDescribeRequest, DescribeClusterRequest, DescribeConfigsRequest, DescribeGroupsRequest, FetchRequest, FindCoordinatorRequest,
    GroupId, IncrementalAlterConfigsRequest, ListGroupsRequest, ListOffsetsRequest, MetadataRequest,
    OffsetCommitRequest, OffsetFetchRequest, ProduceRequest, TopicName,
};
use kafka_protocol::protocol::StrBytes;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Bytes a fetch asks a partition for at most (and the whole reply for).
pub(crate) const FETCH_BYTES: i32 = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Broker {
    pub id: i32,
    pub host: String,
    pub port: u16,
    pub rack: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PartitionMeta {
    pub index: i32,
    pub leader: i32,
    pub replicas: Vec<i32>,
    pub isr: Vec<i32>,
    pub error: i16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TopicMeta {
    pub name: String,
    pub internal: bool,
    pub error: i16,
    pub partitions: Vec<PartitionMeta>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Metadata {
    pub cluster_id: Option<String>,
    pub controller: i32,
    pub brokers: Vec<Broker>,
    pub topics: Vec<TopicMeta>,
}

impl Metadata {
    pub(crate) fn topic(&self, name: &str) -> Option<&TopicMeta> {
        self.topics.iter().find(|topic| topic.name == name)
    }

    pub(crate) fn broker(&self, id: i32) -> Option<&Broker> {
        self.brokers.iter().find(|broker| broker.id == id)
    }
}

/// One partition's answer to a fetch.
pub(crate) struct Fetched {
    pub messages: Vec<Message>,
    pub log_start: i64,
    /// Where the next fetch starts.
    pub next: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigEntry {
    pub name: String,
    pub value: Option<String>,
    pub read_only: bool,
    pub source: i8,
    pub sensitive: bool,
}

/// How often a controller or a coordinator that moved is looked up again.
const CONTROLLER_TRIES: usize = 8;
const NOT_CONTROLLER: i16 = 41;
const GROUP_ID_NOT_FOUND: i16 = 69;
const COORDINATOR_LOAD_IN_PROGRESS: i16 = 14;
const NOT_COORDINATOR: i16 = 16;

fn refused_by_coordinator(code: i16) -> bool {
    matches!(code, COORDINATOR_LOAD_IN_PROGRESS | NOT_COORDINATOR)
}

pub(crate) const RESOURCE_TOPIC: i8 = 2;
pub(crate) const RESOURCE_BROKER: i8 = 4;

/// `(group id, protocol type, state)` of each group, and whether some are missing.
pub(crate) type Groups = (Vec<(String, String, String)>, bool);

/// Which broker a request goes to.
#[derive(Clone, Copy)]
enum To {
    /// Whichever is at hand.
    Any,
    Broker(i32),
}

pub(crate) struct Cluster {
    config: Arc<Config>,
    tls: Option<Arc<rustls::ClientConfig>>,
    /// Open connections by broker id; the bootstrap ones are under `bootstrap`.
    conns: HashMap<i32, Conn>,
    bootstrap: Option<Conn>,
    /// The brokers of the last metadata reply.
    brokers: HashMap<i32, (String, u16)>,
    /// The ranges of the latest CONSUME commands, the newest first (`exec`).
    pub(crate) kept: std::collections::VecDeque<crate::exec::Kept>,
    /// A request that changes something went out since [`Cluster::begin_command`]: the command is not run again.
    changed: bool,
}

fn utf8(bytes: &StrBytes) -> String {
    bytes.as_str().to_owned()
}

fn topic_name(name: &str) -> TopicName {
    TopicName(StrBytes::from_string(name.to_owned()))
}

fn str_bytes(text: &str) -> StrBytes {
    StrBytes::from_string(text.to_owned())
}

impl Cluster {
    pub(crate) fn new(config: Arc<Config>, tls: Option<Arc<rustls::ClientConfig>>) -> Self {
        Self { config, tls, conns: HashMap::new(), bootstrap: None, brokers: HashMap::new(), kept: Default::default(), changed: false }
    }

    pub(crate) fn begin_command(&mut self) {
        self.changed = false;
    }

    /// Whether a request that changes something was sent for the command being run.
    pub(crate) fn changed(&self) -> bool {
        self.changed
    }

    pub(crate) fn config(&self) -> &Config {
        &self.config
    }

    fn open(&self, host: &str, port: u16, control: &Control<'_>) -> Result<Conn, BackendError> {
        // With routes (a tunnel) a broker is dialled only where a route sends it, or at an address of the bootstrap list (the local
        // forwards themselves): any other would be dialled outside the tunnel.
        let listed = self.config.brokers.iter().any(|(name, listed)| *listed == port && name.eq_ignore_ascii_case(host));
        if self.config.routed() && !self.config.is_routed(host, port) && !listed {
            return Err(BackendError::with_code(
                "connect.unrouted_broker",
                format!(
                    "the broker advertises {host}:{port}, which the SSH tunnel does not forward: add it to the bootstrap servers of the connection"
                ),
            ));
        }
        Conn::open(&self.config, self.tls.as_ref(), host, port, control)
    }

    /// A connection to a broker of the bootstrap list (or, failing that, to one the metadata named).
    fn bootstrap_conn(&mut self, control: &Control<'_>) -> Result<&mut Conn, BackendError> {
        if self.bootstrap.as_ref().is_some_and(|conn| conn.broken) {
            self.bootstrap = None;
        }
        if self.bootstrap.is_none() {
            // A bootstrap entry that is a tunnel's local forward is opened as the broker it forwards to.
            let mut candidates: Vec<(String, u16)> = self.config.brokers.iter().map(|(host, port)| self.config.bootstrap_name(host, *port)).collect();
            candidates.extend(self.brokers.values().cloned());
            let mut last = None;
            for (host, port) in candidates {
                control.check()?;
                match self.open(&host, port, control) {
                    Ok(conn) => {
                        self.bootstrap = Some(conn);
                        last = None;
                        break;
                    }
                    // A wrong password is the same on every broker: say it at once.
                    Err(error) if error.code.as_deref() == Some("connect.auth_failed") => return Err(error),
                    Err(error) => last = Some(error),
                }
            }
            if let Some(error) = last {
                return Err(error);
            }
        }
        Ok(self.bootstrap.as_mut().expect("opened above"))
    }

    fn broker_conn(&mut self, id: i32, control: &Control<'_>) -> Result<&mut Conn, BackendError> {
        if self.conns.get(&id).is_some_and(|conn| conn.broken) {
            self.conns.remove(&id);
        }
        if !self.conns.contains_key(&id) {
            let (host, port) = self
                .brokers
                .get(&id)
                .cloned()
                .ok_or_else(|| BackendError::with_code("kafka.unknown_broker", format!("broker {id} is not in the cluster metadata")))?;
            let conn = self.open(&host, port, control)?;
            self.conns.insert(id, conn);
        }
        Ok(self.conns.get_mut(&id).expect("inserted above"))
    }

    /// A request to whichever broker is at hand.
    pub(crate) fn call_any<R: kafka_protocol::protocol::Request>(
        &mut self,
        request: &R,
        cap: i16,
        control: &Control<'_>,
    ) -> Result<R::Response, BackendError> {
        self.call(To::Any, request, cap, control)
    }

    pub(crate) fn call_broker<R: kafka_protocol::protocol::Request>(
        &mut self,
        id: i32,
        request: &R,
        cap: i16,
        control: &Control<'_>,
    ) -> Result<R::Response, BackendError> {
        self.call(To::Broker(id), request, cap, control)
    }

    fn conn(&mut self, to: To, control: &Control<'_>) -> Result<&mut Conn, BackendError> {
        match to {
            To::Any => self.bootstrap_conn(control),
            To::Broker(id) => self.broker_conn(id, control),
        }
    }

    fn open_conn(&self, to: To) -> Option<&Conn> {
        match to {
            To::Any => self.bootstrap.as_ref(),
            To::Broker(id) => self.conns.get(&id),
        }
    }

    /// Sends a request. A connection kept from an earlier command may have been closed by the broker since (it closes idle ones and
    /// expired sign-ins): a read that got no reply at all is asked once more on a new one; a change is never sent twice, so the
    /// connection is tried before the change goes out on it.
    fn call<R: kafka_protocol::protocol::Request>(
        &mut self,
        to: To,
        request: &R,
        cap: i16,
        control: &Control<'_>,
    ) -> Result<R::Response, BackendError> {
        let reused = self.open_conn(to).is_some_and(|conn| !conn.broken);
        let write = mutates(R::KEY);
        if reused && write {
            // A ping that fails leaves the connection broken, and `conn` below opens another.
            match self.conn(to, control)?.ping(control) {
                Err(error) if error.code == cancelled().code => return Err(error),
                _ => {}
            }
        }
        self.conn(to, control)?;
        self.changed |= write;
        match self.conn(to, control)?.call(request, cap, control) {
            Err(_) if reused && !write && self.open_conn(to).is_some_and(Conn::closed_before_reply) => {
                self.conn(to, control)?.call(request, cap, control)
            }
            other => other,
        }
    }

    /// A request only the controller takes: creating and deleting topics and adding partitions. A ZooKeeper cluster's other brokers
    /// answer it with NOT_CONTROLLER (`refused`), which carried nothing out: the controller is looked up again and asked.
    fn call_controller<R: kafka_protocol::protocol::Request>(
        &mut self,
        request: &R,
        cap: i16,
        control: &Control<'_>,
        refused: impl Fn(&R::Response) -> bool,
    ) -> Result<R::Response, BackendError> {
        let mut tries = 0;
        loop {
            let controller = self.metadata(Some(&[]), control)?.controller;
            let to = if self.brokers.contains_key(&controller) { To::Broker(controller) } else { To::Any };
            let response = match self.call(to, request, cap, control) {
                // A tunnel forwards the listed brokers only: one of those may still pass the request on (KRaft does).
                Err(error) if error.code.as_deref() == Some("connect.unrouted_broker") => self.call(To::Any, request, cap, control)?,
                other => other?,
            };
            tries += 1;
            if tries == CONTROLLER_TRIES || !refused(&response) {
                return Ok(response);
            }
            control.check()?;
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }

    /// A change a group's coordinator takes. One that answers that it is not the coordinator, or is still loading (`refused` gives
    /// that code), is looked up again and asked. NOT_COORDINATOR can follow the write, from one that lost its place during it: the
    /// second value says that one answered so, and whatever goes wrong after that leaves the outcome open.
    fn call_coordinator<R: kafka_protocol::protocol::Request>(
        &mut self,
        group: &str,
        request: &R,
        cap: i16,
        control: &Control<'_>,
        refused: impl Fn(&R::Response) -> Option<i16>,
    ) -> Result<(R::Response, bool), BackendError> {
        let (mut tries, mut moved) = (0, false);
        loop {
            let response = self.coordinator(group, control).and_then(|coordinator| self.call_broker(coordinator, request, cap, control));
            let response = response.map_err(|error| if moved { outcome_unknown(error) } else { error })?;
            tries += 1;
            let code = refused(&response);
            if tries == CONTROLLER_TRIES || code.is_none() {
                return Ok((response, moved));
            }
            moved |= code == Some(NOT_COORDINATOR);
            control.check().map_err(|error| if moved { outcome_unknown(error) } else { error })?;
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }

    /// The brokers of a reply are the ones later requests go to; connections to brokers that left the cluster (or changed address)
    /// are dropped.
    fn set_brokers(&mut self, brokers: &[Broker]) {
        self.brokers = brokers.iter().map(|broker| (broker.id, (broker.host.clone(), broker.port))).collect();
        self.conns.retain(|id, conn| self.brokers.get(id).is_some_and(|(host, port)| *host == conn.host && *port == conn.port));
    }

    /// The metadata of `topics` (every topic for `None`); the brokers of the reply become the
    /// ones later requests are routed to.
    pub(crate) fn metadata(&mut self, topics: Option<&[String]>, control: &Control<'_>) -> Result<Metadata, BackendError> {
        let mut request = MetadataRequest::default();
        request.allow_auto_topic_creation = false;
        request.topics = topics.map(|names| {
            names
                .iter()
                .map(|name| {
                    let mut topic = kafka_protocol::messages::metadata_request::MetadataRequestTopic::default();
                    topic.name = Some(topic_name(name));
                    topic
                })
                .collect()
        });
        let response = self.call_any(&request, 9, control)?;
        check(response.error_code, "Metadata", None).ok();
        let brokers: Vec<Broker> = response
            .brokers
            .iter()
            .map(|broker| Broker {
                id: broker.node_id.0,
                host: utf8(&broker.host),
                port: u16::try_from(broker.port).unwrap_or(0),
                rack: broker.rack.as_ref().map(utf8),
            })
            .collect();
        self.set_brokers(&brokers);
        let topics: Vec<TopicMeta> = response
            .topics
            .iter()
            .filter_map(|topic| {
                Some(TopicMeta {
                    name: utf8(&topic.name.as_ref()?.0),
                    internal: topic.is_internal,
                    error: topic.error_code,
                    partitions: topic
                        .partitions
                        .iter()
                        .map(|partition| PartitionMeta {
                            index: partition.partition_index,
                            leader: partition.leader_id.0,
                            replicas: partition.replica_nodes.iter().map(|id| id.0).collect(),
                            isr: partition.isr_nodes.iter().map(|id| id.0).collect(),
                            error: partition.error_code,
                        })
                        .collect(),
                })
            })
            .collect();
        Ok(Metadata {
            cluster_id: response.cluster_id.as_ref().map(utf8),
            controller: response.controller_id.0,
            brokers,
            topics,
        })
    }

    /// The metadata of one topic, or an error that says it does not exist.
    pub(crate) fn topic_meta(&mut self, topic: &str, control: &Control<'_>) -> Result<(Metadata, TopicMeta), BackendError> {
        let metadata = self.metadata(Some(&[topic.to_owned()]), control)?;
        let found = metadata.topic(topic).cloned();
        match found {
            Some(found) if found.error == 0 => Ok((metadata, found)),
            Some(found) => Err(check(found.error, &format!("topic `{topic}`"), None).unwrap_err()),
            None => Err(BackendError::with_code("kafka.unknown_topic_or_partition", format!("topic `{topic}` does not exist"))),
        }
    }

    /// `(partition -> offset)` for `partitions` of `topic` at `timestamp` (-2 earliest, -1 latest, or
    /// a time in milliseconds). An offset of -1 says no message is at or after the time.
    pub(crate) fn list_offsets(
        &mut self,
        topic: &TopicMeta,
        partitions: &[i32],
        timestamp: i64,
        control: &Control<'_>,
    ) -> Result<BTreeMap<i32, i64>, BackendError> {
        let mut by_leader: BTreeMap<i32, Vec<i32>> = BTreeMap::new();
        for index in partitions {
            let partition = topic
                .partitions
                .iter()
                .find(|partition| partition.index == *index)
                .ok_or_else(|| BackendError::with_code("kafka.unknown_topic_or_partition", format!("topic `{}` has no partition {index}", topic.name)))?;
            by_leader.entry(partition.leader).or_default().push(*index);
        }
        let mut offsets = BTreeMap::new();
        for (leader, indexes) in by_leader {
            if leader < 0 {
                return Err(BackendError::with_code(
                    "kafka.leader_not_available",
                    format!("partition {} of `{}` has no leader", indexes[0], topic.name),
                )
                .retryable());
            }
            let mut request = ListOffsetsRequest::default();
            request.replica_id = BrokerId(-1);
            request.isolation_level = 0;
            let mut entry = kafka_protocol::messages::list_offsets_request::ListOffsetsTopic::default();
            entry.name = topic_name(&topic.name);
            entry.partitions = indexes
                .iter()
                .map(|index| {
                    let mut partition = kafka_protocol::messages::list_offsets_request::ListOffsetsPartition::default();
                    partition.partition_index = *index;
                    partition.current_leader_epoch = -1;
                    partition.timestamp = timestamp;
                    partition
                })
                .collect();
            request.topics = vec![entry];
            let response = self.call_broker(leader, &request, 6, control)?;
            let answers: Vec<(i32, i16, i64)> = response
                .topics
                .iter()
                .flat_map(|answered| &answered.partitions)
                .map(|answer| (answer.partition_index, answer.error_code, answer.offset))
                .collect();
            offsets.extend(offsets_of(&topic.name, &indexes, &answers)?);
        }
        Ok(offsets)
    }

    /// One fetch of `partition` from `offset` on, up to `max_bytes`. A reply is whole batches: what they hold at `floor` or after is
    /// returned.
    pub(crate) fn fetch(
        &mut self,
        topic: &TopicMeta,
        partition: i32,
        offset: i64,
        floor: i64,
        max_bytes: i32,
        control: &Control<'_>,
    ) -> Result<Fetched, BackendError> {
        let leader = topic
            .partitions
            .iter()
            .find(|candidate| candidate.index == partition)
            .map(|partition| partition.leader)
            .ok_or_else(|| BackendError::with_code("kafka.unknown_topic_or_partition", format!("topic `{}` has no partition {partition}", topic.name)))?;
        if leader < 0 {
            return Err(BackendError::with_code("kafka.leader_not_available", format!("partition {partition} of `{}` has no leader", topic.name)).retryable());
        }
        let mut request = FetchRequest::default();
        request.replica_id = BrokerId(-1);
        request.max_wait_ms = 500;
        request.min_bytes = 1;
        request.max_bytes = max_bytes;
        request.isolation_level = 0;
        request.session_id = 0;
        request.session_epoch = -1;
        let mut entry = kafka_protocol::messages::fetch_request::FetchTopic::default();
        entry.topic = topic_name(&topic.name);
        let mut part = kafka_protocol::messages::fetch_request::FetchPartition::default();
        part.partition = partition;
        part.current_leader_epoch = -1;
        part.fetch_offset = offset;
        part.last_fetched_epoch = -1;
        part.log_start_offset = -1;
        part.partition_max_bytes = max_bytes;
        entry.partitions = vec![part];
        request.topics = vec![entry];
        // A broker that throttles the client (a byte-rate quota) answers a fetch with no data and says how long to wait.
        let started = std::time::Instant::now();
        let data = loop {
            let response = self.call_broker(leader, &request, 11, control)?;
            check(response.error_code, "Fetch", None)?;
            let throttle = u64::try_from(response.throttle_time_ms).unwrap_or(0);
            let found = response.responses.into_iter().flat_map(|topic| topic.partitions).find(|data| data.partition_index == partition);
            match found {
                Some(data) => break data,
                None if throttle > 0 && started.elapsed() < control.timeout => {
                    let until = std::time::Instant::now() + std::time::Duration::from_millis(throttle.min(10_000));
                    while std::time::Instant::now() < until {
                        control.check()?;
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
                None => return Err(BackendError::with_code("connect.protocol", "the broker's fetch reply does not hold the partition")),
            }
        };
        check(data.error_code, &format!("Fetch {}:{partition}", topic.name), None)?;
        let raw = data.records.unwrap_or_default();
        let decoded = records::decode(raw, partition, floor)?;
        let last = decoded.messages.last().map(|message| message.offset.saturating_add(1));
        let next = decoded.next.into_iter().chain(last).max().unwrap_or(offset).max(offset);
        Ok(Fetched { messages: decoded.messages, log_start: data.log_start_offset, next })
    }

    /// Writes one record to `partition` of `topic`; the offset it got, and the time the broker stamped it with if the topic does.
    pub(crate) fn produce(
        &mut self,
        topic: &TopicMeta,
        partition: i32,
        batch: Bytes,
        control: &Control<'_>,
    ) -> Result<(i64, Option<i64>), BackendError> {
        let leader = topic
            .partitions
            .iter()
            .find(|candidate| candidate.index == partition)
            .map(|partition| partition.leader)
            .ok_or_else(|| BackendError::with_code("kafka.unknown_topic_or_partition", format!("topic `{}` has no partition {partition}", topic.name)))?;
        if leader < 0 {
            return Err(BackendError::with_code("kafka.leader_not_available", format!("partition {partition} of `{}` has no leader", topic.name)).retryable());
        }
        let mut request = ProduceRequest::default();
        request.acks = -1;
        request.timeout_ms = i32::try_from(self.config.request_timeout.as_millis().min(30_000)).unwrap_or(30_000);
        let mut entry = kafka_protocol::messages::produce_request::TopicProduceData::default();
        entry.name = topic_name(&topic.name);
        let mut data = kafka_protocol::messages::produce_request::PartitionProduceData::default();
        data.index = partition;
        data.records = Some(batch);
        entry.partition_data = vec![data];
        request.topic_data = vec![entry];
        let response = self.call_broker(leader, &request, 7, control)?;
        let answer = response
            .responses
            .into_iter()
            .flat_map(|topic| topic.partition_responses)
            .find(|answer| answer.index == partition)
            .ok_or_else(|| BackendError::with_code("connect.protocol", "the broker's produce reply does not hold the partition"))?;
        let message = answer.error_message.as_ref().map(utf8);
        check_produce(answer.error_code, &format!("Produce {}:{partition}", topic.name), message.as_deref())?;
        Ok((answer.base_offset, Some(answer.log_append_time_ms).filter(|millis| *millis >= 0)))
    }

    pub(crate) fn create_topic(
        &mut self,
        name: &str,
        partitions: i32,
        replication: i16,
        configs: &[(String, String)],
        control: &Control<'_>,
    ) -> Result<(), BackendError> {
        let mut topic = kafka_protocol::messages::create_topics_request::CreatableTopic::default();
        topic.name = topic_name(name);
        topic.num_partitions = partitions;
        topic.replication_factor = replication;
        topic.configs = configs
            .iter()
            .map(|(key, value)| {
                let mut config = kafka_protocol::messages::create_topics_request::CreatableTopicConfig::default();
                config.name = str_bytes(key);
                config.value = Some(str_bytes(value));
                config
            })
            .collect();
        let mut request = CreateTopicsRequest::default();
        request.topics = vec![topic];
        request.timeout_ms = 30_000;
        let response = self.call_controller(&request, 5, control, |response| response.topics.iter().any(|result| result.error_code == NOT_CONTROLLER))?;
        for result in response.topics {
            let message = result.error_message.as_ref().map(utf8);
            check_change(result.error_code, &format!("CreateTopics {name}"), message.as_deref())?;
        }
        Ok(())
    }

    pub(crate) fn delete_topic(&mut self, name: &str, control: &Control<'_>) -> Result<(), BackendError> {
        let mut request = DeleteTopicsRequest::default();
        request.topic_names = vec![topic_name(name)];
        request.timeout_ms = 30_000;
        let response = self.call_controller(&request, 4, control, |response| response.responses.iter().any(|result| result.error_code == NOT_CONTROLLER))?;
        for result in response.responses {
            let message = result.error_message.as_ref().map(utf8);
            check_change(result.error_code, &format!("DeleteTopics {name}"), message.as_deref())?;
        }
        Ok(())
    }

    pub(crate) fn add_partitions(&mut self, name: &str, total: i32, control: &Control<'_>) -> Result<(), BackendError> {
        let mut topic = kafka_protocol::messages::create_partitions_request::CreatePartitionsTopic::default();
        topic.name = topic_name(name);
        topic.count = total;
        topic.assignments = None;
        let mut request = CreatePartitionsRequest::default();
        request.topics = vec![topic];
        request.timeout_ms = 30_000;
        let response = self.call_controller(&request, 2, control, |response| response.results.iter().any(|result| result.error_code == NOT_CONTROLLER))?;
        for result in response.results {
            let message = result.error_message.as_ref().map(utf8);
            check_change(result.error_code, &format!("CreatePartitions {name}"), message.as_deref())?;
        }
        Ok(())
    }

    /// The configuration of a topic (`RESOURCE_TOPIC`) or of a broker (`RESOURCE_BROKER`, by id).
    pub(crate) fn describe_configs(&mut self, resource: i8, name: &str, control: &Control<'_>) -> Result<Vec<ConfigEntry>, BackendError> {
        let mut entry = kafka_protocol::messages::describe_configs_request::DescribeConfigsResource::default();
        entry.resource_type = resource;
        entry.resource_name = str_bytes(name);
        entry.configuration_keys = None;
        let mut request = DescribeConfigsRequest::default();
        request.resources = vec![entry];
        let response = if resource == RESOURCE_BROKER {
            // A broker's own configuration is answered by that broker.
            match name.parse::<i32>().ok().filter(|id| self.brokers.contains_key(id)) {
                Some(id) => self.call_broker(id, &request, 4, control)?,
                None => self.call_any(&request, 4, control)?,
            }
        } else {
            self.call_any(&request, 4, control)?
        };
        let mut entries = Vec::new();
        for result in response.results {
            let message = result.error_message.as_ref().map(utf8);
            check(result.error_code, &format!("DescribeConfigs {name}"), message.as_deref())?;
            entries.extend(result.configs.into_iter().map(|config| ConfigEntry {
                name: utf8(&config.name),
                value: config.value.as_ref().map(utf8),
                read_only: config.read_only,
                source: config.config_source,
                sensitive: config.is_sensitive,
            }));
        }
        Ok(entries)
    }

    /// `(name, Some(value))` sets a topic config, `(name, None)` removes it (back to the default).
    pub(crate) fn alter_topic_configs(&mut self, topic: &str, changes: &[(String, Option<String>)], control: &Control<'_>) -> Result<(), BackendError> {
        let mut resource = kafka_protocol::messages::incremental_alter_configs_request::AlterConfigsResource::default();
        resource.resource_type = RESOURCE_TOPIC;
        resource.resource_name = str_bytes(topic);
        resource.configs = changes
            .iter()
            .map(|(name, value)| {
                let mut config = kafka_protocol::messages::incremental_alter_configs_request::AlterableConfig::default();
                config.name = str_bytes(name);
                // 0 SET, 1 DELETE.
                config.config_operation = if value.is_some() { 0 } else { 1 };
                config.value = value.as_deref().map(str_bytes);
                config
            })
            .collect();
        let mut request = IncrementalAlterConfigsRequest::default();
        request.resources = vec![resource];
        let response = self.call_any(&request, 1, control)?;
        for result in response.responses {
            let message = result.error_message.as_ref().map(utf8);
            check_change(result.error_code, &format!("AlterConfigs {topic}"), message.as_deref())?;
        }
        Ok(())
    }

    /// Cluster id, controller and brokers by `DescribeCluster`, or by the metadata of a broker too old to know it.
    pub(crate) fn describe_cluster(&mut self, control: &Control<'_>) -> Result<Metadata, BackendError> {
        let has = self.bootstrap_conn(control)?.supports(ApiKey::DescribeCluster as i16);
        if has {
            let mut request = DescribeClusterRequest::default();
            request.include_cluster_authorized_operations = false;
            // A broker that did not answer will not answer for the metadata either: the wait is not doubled.
            let response = match self.call_any(&request, 0, control) {
                Ok(response) => Some(response),
                Err(error) if matches!(error.code.as_deref(), Some("connect.protocol" | "kafka.unsupported")) => None,
                Err(error) => return Err(error),
            };
            if let Some(response) = response {
                if response.error_code == 0 {
                    let brokers: Vec<Broker> = response
                        .brokers
                        .iter()
                        .map(|broker| Broker {
                            id: broker.broker_id.0,
                            host: utf8(&broker.host),
                            port: u16::try_from(broker.port).unwrap_or(0),
                            rack: broker.rack.as_ref().map(utf8),
                        })
                        .collect();
                    self.set_brokers(&brokers);
                    return Ok(Metadata {
                        cluster_id: Some(utf8(&response.cluster_id)),
                        controller: response.controller_id.0,
                        brokers,
                        topics: Vec::new(),
                    });
                }
            }
        }
        self.metadata(Some(&[]), control)
    }

    /// The version of the broker as far as the protocol tells: the newest `Fetch` it speaks.
    pub(crate) fn protocol_hint(&mut self, control: &Control<'_>) -> Result<String, BackendError> {
        let conn = self.bootstrap_conn(control)?;
        Ok(version_hint(conn.max_version(ApiKey::Fetch as i16), conn.max_version(ApiKey::DescribeCluster as i16).is_some()))
    }

    /// The id of the broker that coordinates `group`.
    fn coordinator(&mut self, group: &str, control: &Control<'_>) -> Result<i32, BackendError> {
        let mut request = FindCoordinatorRequest::default();
        request.key = str_bytes(group);
        request.key_type = 0;
        let response = self.call_any(&request, 3, control)?;
        let message = response.error_message.as_ref().map(utf8);
        check(response.error_code, &format!("FindCoordinator {group}"), message.as_deref())?;
        // The coordinator may be a broker the metadata has not named yet.
        self.brokers.entry(response.node_id.0).or_insert_with(|| (utf8(&response.host), u16::try_from(response.port).unwrap_or(0)));
        Ok(response.node_id.0)
    }

    /// Every group of every broker, and whether a broker could not be asked (its groups are missing). With no broker answering it
    /// is that error.
    pub(crate) fn list_groups(&mut self, metadata: &Metadata, control: &Control<'_>) -> Result<Groups, BackendError> {
        let mut groups: BTreeMap<String, (String, String)> = BTreeMap::new();
        let request = ListGroupsRequest::default();
        let (mut answered, mut failure) = (false, None);
        for broker in &metadata.brokers {
            self.brokers.entry(broker.id).or_insert_with(|| (broker.host.clone(), broker.port));
            match self.call_broker(broker.id, &request, 4, control) {
                Ok(response) => {
                    answered = true;
                    check(response.error_code, &format!("ListGroups on broker {}", broker.id), None)?;
                    for group in response.groups {
                        groups.insert(utf8(&group.group_id.0), (utf8(&group.protocol_type), utf8(&group.group_state)));
                    }
                }
                Err(error) if error.code.as_deref() == Some(engine_driver_kit::api::sql::codes::QUERY_CANCELLED) => return Err(error),
                // A broker that is down hides its groups; the others are still listed.
                Err(error) => failure = Some(error),
            }
        }
        let partial = match failure {
            Some(error) if !answered => return Err(error),
            failure => failure.is_some(),
        };
        Ok((groups.into_iter().map(|(id, (protocol, state))| (id, protocol, state)).collect(), partial))
    }

    /// The group as its coordinator describes it. A group of the new consumer protocol (KIP-848, Kafka 4) is described by
    /// `ConsumerGroupDescribe`, which the classic `DescribeGroups` cannot answer for (it says `Dead`); a classic group by `DescribeGroups`.
    /// `Dead` from the classic call is a group that does not exist only once the new call has said so too (or the broker has none).
    pub(crate) fn describe_group(&mut self, group: &str, control: &Control<'_>) -> Result<Group, BackendError> {
        let coordinator = self.coordinator(group, control)?;
        if self.broker_conn(coordinator, control)?.supports(ApiKey::ConsumerGroupDescribe as i16) {
            let mut request = ConsumerGroupDescribeRequest::default();
            request.group_ids = vec![GroupId(str_bytes(group))];
            let response = self.call_broker(coordinator, &request, 1, control)?;
            if let Some(described) = response.groups.into_iter().next() {
                match described.error_code {
                    0 => return Ok(new_protocol_group(coordinator, described)),
                    // GROUP_ID_NOT_FOUND (69): not a group of the new protocol (a classic one, or none); UNSUPPORTED_VERSION (35):
                    // the broker's own refusal of the call. The classic call then answers.
                    69 | 35 => {}
                    code => {
                        let message = described.error_message.as_ref().map(utf8);
                        return Err(check(code, &format!("ConsumerGroupDescribe {group}"), message.as_deref()).unwrap_err());
                    }
                }
            }
        }
        let mut request = DescribeGroupsRequest::default();
        request.groups = vec![GroupId(str_bytes(group))];
        let response = self.call_broker(coordinator, &request, 5, control)?;
        let described = response
            .groups
            .into_iter()
            .next()
            .ok_or_else(|| BackendError::with_code("connect.protocol", "the broker described no group"))?;
        let message = described.error_message.as_ref().map(utf8);
        check(described.error_code, &format!("DescribeGroups {group}"), message.as_deref())?;
        Ok(Group {
            state: utf8(&described.group_state),
            protocol_type: utf8(&described.protocol_type),
            protocol: utf8(&described.protocol_data),
            coordinator,
            members: described
                .members
                .iter()
                .map(|member| GroupMember {
                    id: utf8(&member.member_id),
                    client_id: utf8(&member.client_id),
                    host: utf8(&member.client_host),
                    assignment: records::assignment(&member.member_assignment),
                })
                .collect(),
        })
    }

    /// `(topic, partition, committed offset)` of everything `group` committed.
    pub(crate) fn committed(&mut self, group: &str, control: &Control<'_>) -> Result<Vec<(String, i32, i64)>, BackendError> {
        let coordinator = self.coordinator(group, control)?;
        let mut request = OffsetFetchRequest::default();
        request.group_id = GroupId(str_bytes(group));
        request.topics = None;
        let response = self.call_broker(coordinator, &request, 7, control)?;
        check(response.error_code, &format!("OffsetFetch {group}"), None)?;
        let mut committed = Vec::new();
        for topic in response.topics {
            for partition in topic.partitions {
                check(partition.error_code, &format!("OffsetFetch {group}"), None)?;
                if partition.committed_offset >= 0 {
                    committed.push((utf8(&topic.name.0), partition.partition_index, partition.committed_offset));
                }
            }
        }
        Ok(committed)
    }

    /// Commits `offsets` (`(topic, partition, offset)`) for a group that has no member: that is the
    /// only time the coordinator takes a commit that is no member's.
    pub(crate) fn commit(&mut self, group: &str, offsets: &[(String, i32, i64)], control: &Control<'_>) -> Result<(), BackendError> {
        let mut by_topic: BTreeMap<&str, Vec<(i32, i64)>> = BTreeMap::new();
        for (topic, partition, offset) in offsets {
            by_topic.entry(topic).or_default().push((*partition, *offset));
        }
        let mut request = OffsetCommitRequest::default();
        request.group_id = GroupId(str_bytes(group));
        request.generation_id_or_member_epoch = -1;
        request.member_id = StrBytes::from_static_str("");
        request.group_instance_id = None;
        request.retention_time_ms = -1;
        request.topics = by_topic
            .into_iter()
            .map(|(topic, partitions)| {
                let mut entry = kafka_protocol::messages::offset_commit_request::OffsetCommitRequestTopic::default();
                entry.name = topic_name(topic);
                entry.partitions = partitions
                    .into_iter()
                    .map(|(index, offset)| {
                        let mut partition = kafka_protocol::messages::offset_commit_request::OffsetCommitRequestPartition::default();
                        partition.partition_index = index;
                        partition.committed_offset = offset;
                        partition.committed_leader_epoch = -1;
                        partition.committed_metadata = None;
                        partition
                    })
                    .collect();
                entry
            })
            .collect();
        let (response, _) = self.call_coordinator(group, &request, 7, control, |response| {
            response.topics.iter().flat_map(|topic| &topic.partitions).map(|partition| partition.error_code).find(|&code| refused_by_coordinator(code))
        })?;
        for topic in response.topics {
            for partition in topic.partitions {
                check_change(partition.error_code, &format!("OffsetCommit {group} {}:{}", topic.name.0.as_str(), partition.partition_index), None)?;
            }
        }
        Ok(())
    }

    pub(crate) fn delete_group(&mut self, group: &str, control: &Control<'_>) -> Result<(), BackendError> {
        let mut request = DeleteGroupsRequest::default();
        request.groups_names = vec![GroupId(str_bytes(group))];
        let (response, moved) = self.call_coordinator(group, &request, 2, control, |response| {
            response.results.iter().map(|result| result.error_code).find(|&code| refused_by_coordinator(code))
        })?;
        for result in response.results {
            check_change(result.error_code, &format!("DeleteGroups {group}"), None).map_err(|error| {
                // A coordinator that lost its place may have written the deletion first: the next one then knows no such group, or
                // none of them takes it.
                if moved && matches!(result.error_code, GROUP_ID_NOT_FOUND | NOT_COORDINATOR) { outcome_unknown(error) } else { error }
            })?;
        }
        Ok(())
    }
}

/// A group of the new consumer protocol from its `ConsumerGroupDescribe` entry, which names each topic.
fn new_protocol_group(coordinator: i32, described: kafka_protocol::messages::consumer_group_describe_response::DescribedGroup) -> Group {
    Group {
        state: utf8(&described.group_state),
        protocol_type: "consumer".to_owned(),
        protocol: utf8(&described.assignor_name),
        coordinator,
        members: described
            .members
            .iter()
            .map(|member| GroupMember {
                id: utf8(&member.member_id),
                client_id: utf8(&member.client_id),
                host: utf8(&member.client_host),
                assignment: member
                    .assignment
                    .topic_partitions
                    .iter()
                    .map(|entry| {
                        let name = utf8(&entry.topic_name.0);
                        let name = if name.is_empty() { entry.topic_id.to_string() } else { name };
                        (name, entry.partitions.clone())
                    })
                    .collect(),
            })
            .collect(),
    }
}

/// The offsets of `requested` partitions from the `(partition, error code, offset)` answers of a ListOffsets reply: an error code is an
/// error, and a reply that leaves a requested partition out is a broker that does not follow the protocol (never an offset made up).
pub(crate) fn offsets_of(topic: &str, requested: &[i32], answers: &[(i32, i16, i64)]) -> Result<BTreeMap<i32, i64>, BackendError> {
    let mut offsets = BTreeMap::new();
    for (partition, code, offset) in answers {
        check(*code, &format!("ListOffsets {topic}:{partition}"), None)?;
        offsets.insert(*partition, *offset);
    }
    if let Some(missing) = requested.iter().find(|partition| !offsets.contains_key(partition)) {
        return Err(BackendError::with_code(
            "connect.protocol",
            format!("the broker's ListOffsets reply for `{topic}` does not hold partition {missing}"),
        ));
    }
    Ok(offsets)
}

/// What a broker's protocol range says about its version, for the cluster summary: `Fetch` v11 is
/// Kafka 2.3, v12 2.7, v13 3.0 (topic ids), v16 3.7, v17 4.0 (the API keys of a Kafka release only
/// grow, so this is a lower bound).
pub(crate) fn version_hint(fetch_max: Option<i16>, has_describe_cluster: bool) -> String {
    let release = match fetch_max {
        None => return "unknown".to_owned(),
        Some(v) if v >= 18 => "4.1 or newer",
        Some(17) => "4.0",
        Some(16) => "3.7 to 3.9",
        Some(15) => "3.5 to 3.6",
        Some(13..=14) => "3.0 to 3.4",
        Some(12) => "2.7 to 2.8",
        Some(11) => "2.3 to 2.6",
        Some(_) => "older than 2.3",
    };
    let _ = has_describe_cluster;
    format!("Kafka {release}")
}

pub(crate) struct GroupMember {
    pub id: String,
    pub client_id: String,
    pub host: String,
    /// `(topic, partitions)` the member was assigned.
    pub assignment: Vec<(String, Vec<i32>)>,
}

pub(crate) struct Group {
    pub state: String,
    pub protocol_type: String,
    pub protocol: String,
    pub coordinator: i32,
    pub members: Vec<GroupMember>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{api_versions, metadata, name, reply, serve, Answer, Fake, Seen};
    use kafka_protocol::messages::produce_response::{PartitionProduceResponse, TopicProduceResponse};
    use kafka_protocol::messages::ProduceResponse;
    use std::time::Duration;

    fn cluster(port: u16) -> Cluster {
        Cluster::new(Arc::new(Config::parse(&format!("kafka://127.0.0.1:{port}")).unwrap()), None)
    }

    /// `run` with a control that never cancels.
    fn quiet<T>(timeout: Duration, run: impl FnOnce(&Control<'_>) -> T) -> T {
        run(&Control { cancelled: &|| false, timeout })
    }

    const SOON: Duration = Duration::from_secs(5);

    fn produced(code: i16, version: i16) -> Answer {
        let partition = PartitionProduceResponse::default().with_index(0).with_error_code(code).with_base_offset(5);
        let topic = TopicProduceResponse::default().with_name(TopicName(name("t"))).with_partition_responses(vec![partition]);
        reply(&ProduceResponse::default().with_responses(vec![topic]), version)
    }

    /// A broker whose first connection is closed right after it answered for the metadata, as an idle one is.
    fn idle_closing() -> Fake {
        serve(|seen: &Seen, port| match seen.api {
            ApiKey::ApiVersions => Answer::Reply(api_versions(seen.version)),
            ApiKey::Metadata if seen.conn < 2 => Answer::ReplyThenClose(metadata(port, seen.version)),
            ApiKey::Metadata => Answer::Reply(metadata(port, seen.version)),
            _ => produced(0, seen.version),
        })
    }

    #[test]
    fn a_read_on_a_connection_the_broker_closed_is_asked_again_on_a_new_one() {
        let fake = idle_closing();
        let mut cluster = cluster(fake.port);
        quiet(SOON, |control| {
            cluster.metadata(Some(&[]), control).unwrap();
            cluster.metadata(Some(&[]), control).unwrap();
        });
        let asked: Vec<usize> = fake.seen().iter().filter(|(_, api)| *api == ApiKey::Metadata).map(|(conn, _)| *conn).collect();
        assert_eq!(asked, [0, 1], "one on each connection: the second never reached the closed one");
    }

    /// A broker that answers a produce with `answer`.
    fn producing(answer: impl Fn(i16) -> Answer + Send + Sync + 'static) -> Fake {
        serve(move |seen: &Seen, port| match seen.api {
            ApiKey::ApiVersions => Answer::Reply(api_versions(seen.version)),
            ApiKey::Metadata => Answer::Reply(metadata(port, seen.version)),
            _ => answer(seen.version),
        })
    }

    fn produce_error(fake: &Fake, control: &Control<'_>) -> BackendError {
        let mut cluster = cluster(fake.port);
        let (_, topic) = quiet(SOON, |quiet| cluster.topic_meta("t", quiet)).unwrap();
        cluster.produce(&topic, 0, Bytes::new(), control).unwrap_err()
    }

    #[test]
    fn a_change_whose_reply_is_lost_is_not_one_to_retry_and_says_it_may_be_done() {
        let never = || false;
        for (answer, millis) in [(0, 5000), (1, 300)] {
            let fake = producing(move |_| if answer == 0 { Answer::Close } else { Answer::Silence });
            let error = produce_error(&fake, &Control { cancelled: &never, timeout: Duration::from_millis(millis) });
            assert!(!error.retryable && error.message.contains("may have been applied"), "{}", error.message);
            assert_eq!(fake.count(ApiKey::Produce), 1);
        }
        // A cancel after the send: its own code, so the warning is shown.
        let fake = producing(|_| Answer::Silence);
        let later = std::time::Instant::now() + Duration::from_millis(500);
        let cancel = move || std::time::Instant::now() >= later;
        let error = produce_error(&fake, &Control { cancelled: &cancel, timeout: Duration::from_secs(60) });
        assert_eq!(error.code.as_deref(), Some(crate::wire::CHANGE_UNCONFIRMED));
        assert!(error.message.contains("may have been applied"), "{}", error.message);
        // Answers that can come after the leader appended: NOT_LEADER_OR_FOLLOWER (6), NOT_ENOUGH_REPLICAS_AFTER_APPEND (20),
        // KAFKA_STORAGE_ERROR (56). NOT_ENOUGH_REPLICAS (19) is refused before it.
        for code in [6, 20, 56] {
            let fake = producing(move |version| produced(code, version));
            let error = produce_error(&fake, &Control { cancelled: &never, timeout: SOON });
            assert!(!error.retryable && error.message.contains("may have been applied"), "{code}: {}", error.message);
        }
        let fake = producing(|version| produced(19, version));
        let error = produce_error(&fake, &Control { cancelled: &never, timeout: SOON });
        assert!(error.retryable && !error.message.contains("may have been applied"), "{}", error.message);
    }

    #[test]
    fn topic_changes_go_to_the_controller_and_again_after_it_moved() {
        use kafka_protocol::messages::create_partitions_response::CreatePartitionsTopicResult;
        use kafka_protocol::messages::create_topics_response::CreatableTopicResult;
        use kafka_protocol::messages::delete_topics_response::DeletableTopicResult;
        use kafka_protocol::messages::metadata_response::MetadataResponseBroker;
        use kafka_protocol::messages::{CreatePartitionsResponse, CreateTopicsResponse, DeleteTopicsResponse, MetadataResponse};
        use std::sync::atomic::{AtomicUsize, Ordering};
        // Broker 2 is the controller. It says once, for each kind of change, that it is not.
        let asked = Arc::new(AtomicUsize::new(0));
        let controller = serve(move |seen: &Seen, _| {
            let code = if seen.api != ApiKey::ApiVersions && asked.fetch_add(1, Ordering::Relaxed).is_multiple_of(2) { NOT_CONTROLLER } else { 0 };
            match seen.api {
                ApiKey::CreateTopics => reply(&CreateTopicsResponse::default().with_topics(vec![CreatableTopicResult::default().with_name(TopicName(name("t"))).with_error_code(code)]), seen.version),
                ApiKey::DeleteTopics => reply(&DeleteTopicsResponse::default().with_responses(vec![DeletableTopicResult::default().with_name(Some(TopicName(name("t")))).with_error_code(code)]), seen.version),
                ApiKey::CreatePartitions => reply(&CreatePartitionsResponse::default().with_results(vec![CreatePartitionsTopicResult::default().with_name(TopicName(name("t"))).with_error_code(code)]), seen.version),
                _ => Answer::Reply(api_versions(seen.version)),
            }
        });
        let second = controller.port;
        let first = serve(move |seen: &Seen, port| match seen.api {
            ApiKey::Metadata => {
                let brokers = [(1, port), (2, second)]
                    .map(|(id, port)| MetadataResponseBroker::default().with_node_id(BrokerId(id)).with_host(name("127.0.0.1")).with_port(i32::from(port)))
                    .to_vec();
                reply(&MetadataResponse::default().with_brokers(brokers).with_controller_id(BrokerId(2)), seen.version)
            }
            _ => Answer::Reply(api_versions(seen.version)),
        });
        let mut cluster = cluster(first.port);
        quiet(SOON, |control| {
            cluster.create_topic("t", 1, 1, &[], control).unwrap();
            cluster.delete_topic("t", control).unwrap();
            cluster.add_partitions("t", 2, control).unwrap();
        });
        for api in [ApiKey::CreateTopics, ApiKey::DeleteTopics, ApiKey::CreatePartitions] {
            assert_eq!((controller.count(api), first.count(api)), (2, 0), "{api:?}");
        }
    }

    #[test]
    fn groups_of_a_broker_that_does_not_answer_are_reported_missing_and_with_none_answering_it_is_an_error() {
        use kafka_protocol::messages::list_groups_response::ListedGroup;
        use kafka_protocol::messages::ListGroupsResponse;
        let fake = serve(|seen: &Seen, port| match seen.api {
            ApiKey::ApiVersions => Answer::Reply(api_versions(seen.version)),
            ApiKey::Metadata => Answer::Reply(metadata(port, seen.version)),
            _ => reply(&ListGroupsResponse::default().with_groups(vec![ListedGroup::default().with_group_id(GroupId(name("g")))]), seen.version),
        });
        let mut cluster = cluster(fake.port);
        // Port 1 of this machine refuses.
        let dead = Broker { id: 2, host: "127.0.0.1".into(), port: 1, rack: None };
        quiet(SOON, |control| {
            let mut listed = cluster.metadata(Some(&[]), control).unwrap();
            assert!(!cluster.list_groups(&listed, control).unwrap().1);
            listed.brokers.push(dead.clone());
            let (groups, partial) = cluster.list_groups(&listed, control).unwrap();
            assert_eq!((groups.len(), partial), (1, true));
            listed.brokers = vec![Broker { id: 3, ..dead.clone() }];
            assert_eq!(cluster.list_groups(&listed, control).unwrap_err().code.as_deref(), Some("connect.io"));
        });
    }

    #[test]
    fn a_controller_that_never_takes_the_request_is_given_up_on() {
        use kafka_protocol::messages::create_topics_response::CreatableTopicResult;
        use kafka_protocol::messages::CreateTopicsResponse;
        let fake = serve(|seen: &Seen, port| match seen.api {
            ApiKey::ApiVersions => Answer::Reply(api_versions(seen.version)),
            ApiKey::Metadata => Answer::Reply(metadata(port, seen.version)),
            _ => reply(&CreateTopicsResponse::default().with_topics(vec![CreatableTopicResult::default().with_name(TopicName(name("t"))).with_error_code(NOT_CONTROLLER)]), seen.version),
        });
        let mut cluster = cluster(fake.port);
        let error = quiet(SOON, |control| cluster.create_topic("t", 1, 1, &[], control)).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("kafka.not_controller"), "{}", error.message);
        assert!(!error.message.contains("may have been applied"), "nothing was done: {}", error.message);
        assert_eq!(fake.count(ApiKey::CreateTopics), CONTROLLER_TRIES);
    }

    #[test]
    fn a_describe_cluster_that_is_not_answered_is_not_waited_for_twice() {
        let fake = serve(|seen: &Seen, _| match seen.api {
            ApiKey::ApiVersions => Answer::Reply(api_versions(seen.version)),
            _ => Answer::Silence,
        });
        let mut cluster = cluster(fake.port);
        let error = quiet(Duration::from_millis(300), |control| cluster.describe_cluster(control).map(|_| ())).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("query.timeout"), "{}", error.message);
        assert_eq!((fake.count(ApiKey::DescribeCluster), fake.count(ApiKey::Metadata)), (1, 0));
    }

    #[test]
    fn a_change_goes_out_once_on_a_connection_that_was_tried_first() {
        let fake = idle_closing();
        let mut cluster = cluster(fake.port);
        quiet(SOON, |control| {
            let (_, topic) = cluster.topic_meta("t", control).unwrap();
            // The leader's connection, then closed: the next request on it finds out.
            cluster.conns.insert(1, Conn::open(&cluster.config.clone(), None, "127.0.0.1", fake.port, control).unwrap());
            cluster.call_broker(1, &MetadataRequest::default(), 9, control).unwrap();
            assert_eq!(cluster.produce(&topic, 0, Bytes::new(), control).unwrap(), (5, None));
        });
        assert_eq!(fake.seen().into_iter().filter(|(_, api)| *api == ApiKey::Produce).collect::<Vec<_>>(), [(2, ApiKey::Produce)]);
    }

    #[test]
    fn a_listoffsets_reply_that_misses_a_partition_or_carries_an_error_is_refused() {
        let answers = [(0, 0, 10), (1, 0, 20)];
        assert_eq!(offsets_of("t", &[0, 1], &answers).unwrap().into_iter().collect::<Vec<_>>(), [(0, 10), (1, 20)]);
        // Asked for three, answered two.
        let error = offsets_of("t", &[0, 1, 2], &answers).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("connect.protocol"));
        assert!(error.message.contains("partition 2") && error.message.contains("`t`"), "{}", error.message);
        // An answer with an error code (6, NotLeaderOrFollower) is that error, and a retryable one.
        let error = offsets_of("t", &[0], &[(0, 6, -1)]).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("kafka.not_leader_or_follower"));
        assert!(error.retryable);
        assert!(offsets_of("t", &[], &[]).unwrap().is_empty());
    }

    #[test]
    fn the_protocol_range_names_the_release_of_the_broker() {
        assert_eq!(version_hint(Some(17), true), "Kafka 4.0");
        assert_eq!(version_hint(Some(11), false), "Kafka 2.3 to 2.6");
        assert_eq!(version_hint(Some(4), false), "Kafka older than 2.3");
        assert_eq!(version_hint(None, false), "unknown");
        assert_eq!(version_hint(Some(20), true), "Kafka 4.1 or newer");
    }
}
