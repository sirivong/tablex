//! The commands of the language (`engine_driver_kit::kafka`) run against a cluster: each one
//! answers with a table (a message browser, a list of topics, groups or brokers, the lag of a
//! group, or a line saying what a change did).
//!
//! * **Paging**: the host asks for `limit` rows after `offset`. A listing is cut here; a message
//!   browser reads the messages that can be in the page (`offset + limit + 1` of each partition,
//!   from the end the order starts at), orders them by time and cuts the page, so the page is
//!   exact and a deep page costs what the pages before it do. No page reads more than
//!   [`MAX_WINDOW`] messages of a partition or scans more than [`SCAN_BUDGET`] messages.
//! * **Order**: newest first (`FROM NEWEST`, the default), otherwise oldest first; messages of
//!   several partitions interleave by their timestamp.
//! * **Nothing is committed**: messages are fetched directly, no consumer group is joined and no
//!   offset is stored.

use crate::cluster::{Cluster, Metadata, TopicMeta, FETCH_BYTES, RESOURCE_BROKER, RESOURCE_TOPIC};
use crate::records::{self, Message, Shape};
use crate::table::{Cell, Table, Ty};
use crate::wire::Control;
use bytes::Bytes;
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::kafka::{Command, Consume, Produce, ResetTo, Resource, Start};
use engine_driver_kit::BackendError;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The most messages of one partition a page may need to read.
pub(crate) const MAX_WINDOW: usize = 100_001;
/// The most bytes of keys and values one request looks at, matching or not.
const SCAN_BUDGET: usize = 256 * 1024 * 1024;
const _: () = assert!(SCAN_BUDGET <= 256 * 1024 * 1024);
/// The most bytes of keys and values one request keeps.
const KEEP_BYTES: usize = 256 * 1024 * 1024;

pub(crate) struct Options {
    pub offset: usize,
    pub limit: usize,
    pub show_internal: bool,
}

pub(crate) struct Outcome {
    pub table: Table,
    /// There are more rows after this page.
    pub truncated: bool,
    pub total: Option<u64>,
    /// For a message page: the shape of the key and of the value of each row.
    pub shapes: Option<Vec<[Shape; 2]>>,
}

impl Outcome {
    fn of(table: Table) -> Self {
        Self { table, truncated: false, total: None, shapes: None }
    }

    /// `table` cut to the page.
    fn paged(mut table: Table, options: &Options) -> Self {
        let total = table.rows.len();
        table.rows.drain(..options.offset.min(total));
        let truncated = table.rows.len() > options.limit;
        table.rows.truncate(options.limit);
        Self { table, truncated, total: Some(total as u64), shapes: None }
    }
}

fn bad(message: impl Into<String>) -> BackendError {
    BackendError::with_code("query.bad_request", message)
}

fn not_pageable(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::QUERY_NOT_PAGEABLE, message)
}

/// Whether `name` can name a topic (Kafka's own rule).
pub(crate) fn valid_topic(name: &str) -> Result<(), BackendError> {
    if name.is_empty() || name == "." || name == ".." || name.len() > 249 {
        return Err(bad("a topic name is 1 to 249 characters, and not . or .."));
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return Err(bad(format!("`{name}` is not a topic name: only letters, digits, `.`, `_` and `-`")));
    }
    Ok(())
}

/// What a broker answers while the cluster is still moving (a leader just elected, a coordinator
/// still loading its log): the request was not carried out, and asking again a moment later does.
fn moving(error: &BackendError) -> bool {
    matches!(
        error.code.as_deref(),
        Some(
            "kafka.not_leader_or_follower"
                | "kafka.leader_not_available"
                | "kafka.coordinator_not_available"
                | "kafka.coordinator_load_in_progress"
                | "kafka.not_coordinator"
        )
    )
}

/// How often a command is asked again while the cluster is moving, and how long between.
const MOVING_TRIES: usize = 24;
const MOVING_PAUSE: std::time::Duration = std::time::Duration::from_millis(250);

pub(crate) fn run(
    cluster: &mut Cluster,
    command: Command,
    options: &Options,
    control: &Control<'_>,
) -> Result<Outcome, BackendError> {
    let mut tries = 0;
    loop {
        match run_once(cluster, command.clone(), options, control) {
            Err(error) if moving(&error) && tries < MOVING_TRIES => {
                tries += 1;
                control.check()?;
                std::thread::sleep(MOVING_PAUSE);
            }
            other => return other,
        }
    }
}

fn run_once(
    cluster: &mut Cluster,
    command: Command,
    options: &Options,
    control: &Control<'_>,
) -> Result<Outcome, BackendError> {
    match command {
        Command::ShowTopics => show_topics(cluster, options, control),
        Command::ShowGroups => show_groups(cluster, options, control),
        Command::ShowBrokers => show_brokers(cluster, options, control),
        Command::ShowCluster => show_cluster(cluster, control),
        Command::ShowConfigs(resource) => show_configs(cluster, &resource, options, control),
        Command::DescribeTopic(name) => describe_topic(cluster, &name, options, control),
        Command::DescribeGroup(name) => describe_group(cluster, &name, options, control),
        Command::Lag(name) => lag(cluster, &name, options, control),
        Command::Consume(consume) => consume_messages(cluster, &consume, options, control),
        write => {
            if options.offset > 0 {
                return Err(not_pageable("a command that changes something runs once, at offset 0"));
            }
            change(cluster, write, control)
        }
    }
}

pub(crate) fn topic_listing(metadata: &Metadata, show_internal: bool) -> Vec<&TopicMeta> {
    let mut topics: Vec<&TopicMeta> = metadata.topics.iter().filter(|topic| show_internal || !topic.internal).collect();
    topics.sort_by(|a, b| a.name.cmp(&b.name));
    topics
}

fn show_topics(cluster: &mut Cluster, options: &Options, control: &Control<'_>) -> Result<Outcome, BackendError> {
    let metadata = cluster.metadata(None, control)?;
    let mut table = Table::new(&[("name", Ty::Text), ("partitions", Ty::Int), ("replication_factor", Ty::Int), ("internal", Ty::Bool)]);
    for topic in topic_listing(&metadata, options.show_internal) {
        let replication = topic.partitions.first().map_or(0, |partition| partition.replicas.len());
        table.rows.push(vec![
            Cell::text(&topic.name),
            Cell::Int(topic.partitions.len() as i64),
            Cell::Int(replication as i64),
            Cell::Bool(topic.internal),
        ]);
    }
    Ok(Outcome::paged(table, options))
}

fn show_groups(cluster: &mut Cluster, options: &Options, control: &Control<'_>) -> Result<Outcome, BackendError> {
    let metadata = cluster.metadata(Some(&[]), control)?;
    let groups = cluster.list_groups(&metadata, control)?;
    let mut table = Table::new(&[("group_id", Ty::Text), ("state", Ty::Text), ("protocol_type", Ty::Text)]);
    for (id, protocol_type, state) in groups {
        table.rows.push(vec![Cell::Text(id), Cell::Text(state), Cell::Text(protocol_type)]);
    }
    Ok(Outcome::paged(table, options))
}

fn show_brokers(cluster: &mut Cluster, options: &Options, control: &Control<'_>) -> Result<Outcome, BackendError> {
    let metadata = cluster.describe_cluster(control)?;
    let mut table = Table::new(&[("id", Ty::Int), ("host", Ty::Text), ("port", Ty::Int), ("rack", Ty::Text), ("controller", Ty::Bool)]);
    let mut brokers = metadata.brokers.clone();
    brokers.sort_by_key(|broker| broker.id);
    for broker in brokers {
        table.rows.push(vec![
            Cell::Int(i64::from(broker.id)),
            Cell::Text(broker.host),
            Cell::Int(i64::from(broker.port)),
            Cell::opt_text(broker.rack),
            Cell::Bool(broker.id == metadata.controller),
        ]);
    }
    Ok(Outcome::paged(table, options))
}

/// What `SHOW CLUSTER` says, also what a connection test reports.
pub(crate) fn cluster_summary(cluster: &mut Cluster, control: &Control<'_>) -> Result<Vec<(&'static str, String)>, BackendError> {
    let metadata = cluster.describe_cluster(control)?;
    let version = cluster.protocol_hint(control)?;
    let controller = metadata
        .broker(metadata.controller)
        .map_or_else(|| metadata.controller.to_string(), |broker| format!("{} ({}:{})", broker.id, broker.host, broker.port));
    Ok(vec![
        ("cluster_id", metadata.cluster_id.clone().unwrap_or_default()),
        ("controller", controller),
        ("brokers", metadata.brokers.len().to_string()),
        ("version", version),
    ])
}

fn show_cluster(cluster: &mut Cluster, control: &Control<'_>) -> Result<Outcome, BackendError> {
    Ok(Outcome::of(Table::properties(cluster_summary(cluster, control)?)))
}

fn source_name(code: i8) -> &'static str {
    match code {
        1 => "DYNAMIC_TOPIC_CONFIG",
        2 => "DYNAMIC_BROKER_CONFIG",
        3 => "DYNAMIC_DEFAULT_BROKER_CONFIG",
        4 => "STATIC_BROKER_CONFIG",
        5 => "DEFAULT_CONFIG",
        6 => "DYNAMIC_BROKER_LOGGER_CONFIG",
        7 => "CLIENT_METRICS_CONFIG",
        8 => "GROUP_CONFIG",
        _ => "UNKNOWN",
    }
}

fn show_configs(cluster: &mut Cluster, resource: &Resource, options: &Options, control: &Control<'_>) -> Result<Outcome, BackendError> {
    let entries = match resource {
        Resource::Topic(name) => cluster.describe_configs(RESOURCE_TOPIC, name, control)?,
        Resource::Broker(id) => {
            cluster.metadata(Some(&[]), control)?;
            cluster.describe_configs(RESOURCE_BROKER, &id.to_string(), control)?
        }
    };
    let mut entries = entries;
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let mut table = Table::new(&[("name", Ty::Text), ("value", Ty::Text), ("source", Ty::Text), ("read_only", Ty::Bool), ("sensitive", Ty::Bool)]);
    for entry in entries {
        table.rows.push(vec![
            Cell::Text(entry.name),
            // A secret is never sent to the app.
            if entry.sensitive { Cell::Null } else { Cell::opt_text(entry.value) },
            Cell::text(source_name(entry.source)),
            Cell::Bool(entry.read_only),
            Cell::Bool(entry.sensitive),
        ]);
    }
    Ok(Outcome::paged(table, options))
}

fn join(ids: &[i32]) -> String {
    ids.iter().map(i32::to_string).collect::<Vec<_>>().join(",")
}

fn describe_topic(cluster: &mut Cluster, name: &str, options: &Options, control: &Control<'_>) -> Result<Outcome, BackendError> {
    let (_, topic) = cluster.topic_meta(name, control)?;
    let indexes: Vec<i32> = topic.partitions.iter().map(|partition| partition.index).collect();
    let low = cluster.list_offsets(&topic, &indexes, -2, control)?;
    let high = cluster.list_offsets(&topic, &indexes, -1, control)?;
    let mut table = Table::new(&[
        ("partition", Ty::Int),
        ("leader", Ty::Int),
        ("replicas", Ty::Text),
        ("isr", Ty::Text),
        ("low", Ty::Long),
        ("high", Ty::Long),
        ("messages", Ty::Long),
    ]);
    let mut partitions = topic.partitions.clone();
    partitions.sort_by_key(|partition| partition.index);
    for partition in partitions {
        let (low, high) = (low.get(&partition.index).copied(), high.get(&partition.index).copied());
        table.rows.push(vec![
            Cell::Int(i64::from(partition.index)),
            if partition.leader >= 0 { Cell::Int(i64::from(partition.leader)) } else { Cell::Null },
            Cell::Text(join(&partition.replicas)),
            Cell::Text(join(&partition.isr)),
            low.map_or(Cell::Null, Cell::Int),
            high.map_or(Cell::Null, Cell::Int),
            low.zip(high).map_or(Cell::Null, |(low, high)| Cell::Int((high - low).max(0))),
        ]);
    }
    Ok(Outcome::paged(table, options))
}

fn assignment_text(assignment: &[(String, Vec<i32>)]) -> String {
    assignment
        .iter()
        .map(|(topic, partitions)| format!("{topic}[{}]", join(partitions)))
        .collect::<Vec<_>>()
        .join("; ")
}

fn describe_group(cluster: &mut Cluster, name: &str, options: &Options, control: &Control<'_>) -> Result<Outcome, BackendError> {
    cluster.metadata(Some(&[]), control)?;
    let group = cluster.describe_group(name, control)?;
    let mut table = Table::new(&[
        ("state", Ty::Text),
        ("protocol_type", Ty::Text),
        ("protocol", Ty::Text),
        ("coordinator", Ty::Int),
        ("member_id", Ty::Text),
        ("client_id", Ty::Text),
        ("host", Ty::Text),
        ("assignment", Ty::Text),
    ]);
    let head = |group: &crate::cluster::Group| {
        vec![Cell::text(&group.state), Cell::text(&group.protocol_type), Cell::text(&group.protocol), Cell::Int(i64::from(group.coordinator))]
    };
    if group.members.is_empty() {
        let mut row = head(&group);
        row.extend([Cell::Null, Cell::Null, Cell::Null, Cell::Null]);
        table.rows.push(row);
    }
    for member in &group.members {
        let mut row = head(&group);
        row.extend([
            Cell::text(&member.id),
            Cell::text(&member.client_id),
            Cell::text(&member.host),
            Cell::Text(assignment_text(&member.assignment)),
        ]);
        table.rows.push(row);
    }
    Ok(Outcome::paged(table, options))
}

fn lag(cluster: &mut Cluster, name: &str, options: &Options, control: &Control<'_>) -> Result<Outcome, BackendError> {
    cluster.metadata(Some(&[]), control)?;
    let group = cluster.describe_group(name, control)?;
    let committed = cluster.committed(name, control)?;
    // Every partition the group committed or is assigned.
    let mut partitions: BTreeSet<(String, i32)> = committed.iter().map(|(topic, partition, _)| (topic.clone(), *partition)).collect();
    for member in &group.members {
        for (topic, assigned) in &member.assignment {
            partitions.extend(assigned.iter().map(|partition| (topic.clone(), *partition)));
        }
    }
    let mut table = Table::new(&[
        ("topic", Ty::Text),
        ("partition", Ty::Int),
        ("committed", Ty::Long),
        ("end", Ty::Long),
        ("lag", Ty::Long),
        ("consumer", Ty::Text),
    ]);
    let topics: BTreeSet<&String> = partitions.iter().map(|(topic, _)| topic).collect();
    let mut ends = std::collections::HashMap::new();
    for topic in topics {
        let (_, meta) = match cluster.topic_meta(topic, control) {
            Ok(found) => found,
            // A topic that was deleted while the group still holds offsets for it.
            Err(error) if error.code.as_deref() == Some("kafka.unknown_topic_or_partition") => continue,
            Err(error) => return Err(error),
        };
        let wanted: Vec<i32> = partitions.iter().filter(|(candidate, _)| candidate == topic).map(|(_, partition)| *partition).collect();
        let known: Vec<i32> = wanted.into_iter().filter(|partition| meta.partitions.iter().any(|candidate| candidate.index == *partition)).collect();
        for (partition, offset) in cluster.list_offsets(&meta, &known, -1, control)? {
            ends.insert((topic.clone(), partition), offset);
        }
    }
    let mut total = 0i64;
    for (topic, partition) in &partitions {
        let committed = committed.iter().find(|(t, p, _)| t == topic && p == partition).map(|(_, _, offset)| *offset);
        let end = ends.get(&(topic.clone(), *partition)).copied();
        let lag = committed.zip(end).map(|(committed, end)| (end - committed).max(0));
        total += lag.unwrap_or(0);
        let consumer = group
            .members
            .iter()
            .find(|member| member.assignment.iter().any(|(t, assigned)| t == topic && assigned.contains(partition)))
            .map(|member| format!("{} ({})", member.client_id, member.host));
        table.rows.push(vec![
            Cell::text(topic),
            Cell::Int(i64::from(*partition)),
            committed.map_or(Cell::Null, Cell::Int),
            end.map_or(Cell::Null, Cell::Int),
            lag.map_or(Cell::Null, Cell::Int),
            Cell::opt_text(consumer),
        ]);
    }
    table.rows.push(vec![Cell::text("(total)"), Cell::Null, Cell::Null, Cell::Null, Cell::Int(total), Cell::Null]);
    Ok(Outcome::paged(table, options))
}

/// Whether a message passes the filter: its key or value text holds it (case-insensitive).
fn matches(filter: Option<&str>, message: &Message) -> bool {
    let Some(filter) = filter else { return true };
    [&message.key, &message.value].into_iter().flatten().any(|bytes| {
        let (text, _) = records::show(bytes);
        text.to_lowercase().contains(filter)
    })
}

/// What the bookkeeping of one kept message costs beyond its bytes (the struct, its header list, the heap slot).
const MESSAGE_OVERHEAD: usize = 64;

fn weigh(message: &Message) -> usize {
    MESSAGE_OVERHEAD
        + message.key.as_ref().map_or(0, Bytes::len)
        + message.value.as_ref().map_or(0, Bytes::len)
        + message.headers.iter().map(|(name, value)| name.len() + value.as_ref().map_or(0, Bytes::len) + MESSAGE_OVERHEAD / 2).sum::<usize>()
}

/// A message with the key it is ranked by: the page keeps the `want` smallest keys of every partition together.
struct Ranked {
    key: (i64, i32, i64),
    message: Message,
}

impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}
impl Eq for Ranked {}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key.cmp(&other.key)
    }
}

/// The messages a page can show, from every partition, in at most `want` slots: a bounded heap that drops the one that would come last
/// when a better one arrives, so a topic of any size costs the page and no more. `newest` ranks the latest time first.
struct Keep {
    want: usize,
    newest: bool,
    heap: std::collections::BinaryHeap<Ranked>,
    bytes: usize,
}

impl Keep {
    fn new(want: usize, newest: bool) -> Self {
        Self { want, newest, heap: std::collections::BinaryHeap::new(), bytes: 0 }
    }

    fn rank(&self, message: &Message) -> (i64, i32, i64) {
        let key = (message.timestamp, message.partition, message.offset);
        // `!` reverses the order of an integer without overflowing at the smallest one.
        if self.newest { (!key.0, !key.1, !key.2) } else { key }
    }

    /// Keeps `message` if it ranks among the best `want`. `Err` when what is kept grows past [`KEEP_BYTES`].
    fn push(&mut self, message: Message) -> Result<(), BackendError> {
        let key = self.rank(&message);
        if self.heap.len() >= self.want && self.heap.peek().is_some_and(|worst| worst.key <= key) {
            return Ok(());
        }
        // A kept message owns its bytes: a slice of the fetch's buffer would keep the whole decompressed frame alive, and the accounting
        // below counts only what the message holds.
        let message = Message {
            key: message.key.map(|bytes| Bytes::copy_from_slice(&bytes)),
            value: message.value.map(|bytes| Bytes::copy_from_slice(&bytes)),
            headers: message.headers.into_iter().map(|(name, value)| (name, value.map(|bytes| Bytes::copy_from_slice(&bytes)))).collect(),
            ..message
        };
        self.bytes += weigh(&message);
        self.heap.push(Ranked { key, message });
        while self.heap.len() > self.want {
            if let Some(dropped) = self.heap.pop() {
                self.bytes -= weigh(&dropped.message);
            }
        }
        if self.bytes > KEEP_BYTES {
            return Err(BackendError::with_code(
                "query.reply_too_large",
                "the messages are too large to show: narrow the range with PARTITION, FROM or FILTER",
            ));
        }
        Ok(())
    }

    /// The kept messages, best first.
    fn into_sorted(self) -> Vec<Message> {
        self.heap.into_sorted_vec().into_iter().map(|ranked| ranked.message).collect()
    }
}

/// The offset a ListOffsets answer holds for `partition`: a reply that leaves one out is a broker that does not follow the protocol.
fn offset_of(offsets: &BTreeMap<i32, i64>, partition: i32, what: &str) -> Result<i64, BackendError> {
    offsets
        .get(&partition)
        .copied()
        .ok_or_else(|| BackendError::with_code("connect.protocol", format!("the broker's {what} offsets do not hold partition {partition}")))
}

struct Scan<'a> {
    topic: &'a TopicMeta,
    filter: Option<&'a str>,
    /// Bytes of keys and values still allowed to be looked at.
    budget: usize,
    /// The budget ended a read before it had what it was asked for.
    cut: bool,
    keep: Keep,
}

impl Scan<'_> {
    /// Reads `[from, to)` of `partition` forward, keeping the matching messages until `need` of them were found. `max_bytes` is what one
    /// fetch asks for.
    fn forward(
        &mut self,
        cluster: &mut Cluster,
        partition: i32,
        range: (i64, i64),
        need: usize,
        max_bytes: i32,
        control: &Control<'_>,
    ) -> Result<usize, BackendError> {
        let (from, to) = range;
        let (mut position, mut found) = (from, 0usize);
        let mut moved = false;
        while position < to && found < need && self.budget > 0 {
            control.check()?;
            let fetched = match cluster.fetch(self.topic, partition, position, max_bytes, control) {
                Ok(fetched) => fetched,
                // Retention moved the start of the log since it was read: start again where it is now.
                Err(error) if error.code.as_deref() == Some("kafka.offset_out_of_range") && !moved => {
                    moved = true;
                    let low = cluster.list_offsets(self.topic, &[partition], -2, control)?;
                    position = offset_of(&low, partition, "earliest")?.max(position.saturating_add(1));
                    continue;
                }
                Err(error) => return Err(error),
            };
            if fetched.log_start > position {
                position = fetched.log_start;
                continue;
            }
            let seen: usize = fetched.messages.iter().map(|message| message.key.as_ref().map_or(0, Bytes::len) + message.value.as_ref().map_or(0, Bytes::len) + 1).sum();
            self.budget = self.budget.saturating_sub(seen.max(1));
            for message in fetched.messages {
                if message.offset >= to {
                    break;
                }
                if matches(self.filter, &message) {
                    self.keep.push(message)?;
                    found += 1;
                    if found >= need {
                        break;
                    }
                }
            }
            if fetched.next <= position {
                break;
            }
            position = fetched.next;
        }
        self.cut |= position < to && found < need && self.budget == 0;
        Ok(found)
    }

    /// The last `need` messages of `[from, to)` that match: chunks from the end, each read forward, until enough were found.
    fn backward(
        &mut self,
        cluster: &mut Cluster,
        partition: i32,
        range: (i64, i64),
        need: usize,
        control: &Control<'_>,
    ) -> Result<(), BackendError> {
        let (from, to) = range;
        let chunk = i64::try_from(need).unwrap_or(i64::MAX).max(1000);
        // About what a chunk of messages takes, not the most a fetch may: a page of 200 does not read 4 MiB each time.
        let max_bytes = i32::try_from(chunk.saturating_mul(512)).unwrap_or(i32::MAX).clamp(64 * 1024, FETCH_BYTES);
        let (mut end, mut found) = (to, 0usize);
        while end > from && found < need && self.budget > 0 {
            let start = end.saturating_sub(chunk).max(from);
            found += self.forward(cluster, partition, (start, end), usize::MAX, max_bytes, control)?;
            end = start;
        }
        self.cut |= end > from && found < need && self.budget == 0;
        Ok(())
    }
}

fn consume_messages(cluster: &mut Cluster, consume: &Consume, options: &Options, control: &Control<'_>) -> Result<Outcome, BackendError> {
    let (_, topic) = cluster.topic_meta(&consume.topic, control)?;
    let partitions: Vec<i32> = match consume.partition {
        Some(partition) if topic.partitions.iter().any(|candidate| candidate.index == partition) => vec![partition],
        Some(partition) => return Err(bad(format!("topic `{}` has no partition {partition} (it has {})", topic.name, topic.partitions.len()))),
        None => {
            let mut all: Vec<i32> = topic.partitions.iter().map(|partition| partition.index).collect();
            all.sort_unstable();
            all
        }
    };
    let want = options.offset.saturating_add(options.limit).saturating_add(1);
    if want > MAX_WINDOW {
        return Err(not_pageable(format!(
            "page {} is deeper than the {MAX_WINDOW} messages one request reads: start nearer with FROM OFFSET or FROM TIMESTAMP, or narrow with PARTITION or FILTER",
            options.offset / options.limit.max(1) + 1
        )));
    }
    let low = cluster.list_offsets(&topic, &partitions, -2, control)?;
    let high = cluster.list_offsets(&topic, &partitions, -1, control)?;
    let mut starts = BTreeMap::new();
    match &consume.start {
        Start::Newest | Start::Oldest => starts.clone_from(&low),
        Start::Offset(offset) => {
            for partition in &partitions {
                let (earliest, latest) = (offset_of(&low, *partition, "earliest")?, offset_of(&high, *partition, "latest")?);
                starts.insert(*partition, (*offset).clamp(earliest.min(latest), latest));
            }
        }
        Start::Timestamp(millis) => {
            let found = cluster.list_offsets(&topic, &partitions, *millis, control)?;
            for partition in &partitions {
                let offset = offset_of(&found, *partition, "timestamp")?;
                // -1: no message at or after the time.
                starts.insert(*partition, if offset < 0 { offset_of(&high, *partition, "latest")? } else { offset });
            }
        }
    }
    let filter = consume.filter.as_deref().map(str::to_lowercase);
    let newest = consume.start == Start::Newest;
    let mut scan = Scan { topic: &topic, filter: filter.as_deref(), budget: SCAN_BUDGET, cut: false, keep: Keep::new(want, newest) };
    let mut total = Some(0u64);
    for partition in &partitions {
        let range = (offset_of(&starts, *partition, "start")?, offset_of(&high, *partition, "latest")?);
        total = total.map(|sum| sum.saturating_add((range.1 - range.0).max(0) as u64));
        if newest {
            scan.backward(cluster, *partition, range, want, control)?;
        } else {
            scan.forward(cluster, *partition, range, want, FETCH_BYTES, control)?;
        }
    }
    let (cut, kept) = (scan.cut, scan.keep.heap.len());
    let messages = scan.keep.into_sorted();
    let truncated = cut || kept > options.offset.saturating_add(options.limit);
    // A filter hides how many messages match: the count is only known without one.
    let total = total.filter(|_| consume.filter.is_none());
    let mut table = Table::new(&[
        ("partition", Ty::Int),
        ("offset", Ty::Long),
        ("timestamp", Ty::Time),
        ("key", Ty::Text),
        ("value", Ty::Text),
        ("headers", Ty::Text),
    ]);
    let mut shapes = Vec::new();
    for message in messages.into_iter().skip(options.offset).take(options.limit) {
        let key = message.key.as_deref().map(records::show);
        let value = message.value.as_deref().map(records::show);
        shapes.push([key.as_ref().map_or(Shape::Text, |(_, shape)| *shape), value.as_ref().map_or(Shape::Text, |(_, shape)| *shape)]);
        table.rows.push(vec![
            Cell::Int(i64::from(message.partition)),
            Cell::Int(message.offset),
            if message.timestamp >= 0 { Cell::Int(message.timestamp) } else { Cell::Null },
            key.map_or(Cell::Null, |(text, _)| Cell::Text(text)),
            value.map_or(Cell::Null, |(text, _)| Cell::Text(text)),
            Cell::opt_text(records::headers_text(&message.headers)),
        ]);
    }
    Ok(Outcome { table, truncated, total, shapes: Some(shapes) })
}

static NEXT_PARTITION: AtomicUsize = AtomicUsize::new(0);

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
}

fn produce(cluster: &mut Cluster, produce: Produce, control: &Control<'_>) -> Result<Outcome, BackendError> {
    let (_, topic) = cluster.topic_meta(&produce.topic, control)?;
    let key = produce.key.map(|payload| Bytes::from(payload.into_bytes()));
    let value = produce.value.map(|payload| Bytes::from(payload.into_bytes()));
    let mut indexes: Vec<i32> = topic.partitions.iter().map(|partition| partition.index).collect();
    indexes.sort_unstable();
    if indexes.is_empty() {
        return Err(BackendError::with_code("kafka.leader_not_available", format!("topic `{}` has no partitions", topic.name)).retryable());
    }
    let partition = match (produce.partition, &key) {
        (Some(partition), _) if indexes.contains(&partition) => partition,
        (Some(partition), _) => return Err(bad(format!("topic `{}` has no partition {partition} (it has {})", topic.name, indexes.len()))),
        // Kafka's own client hashes the key, so the same key keeps its partition.
        (None, Some(key)) => indexes[records::partition_of_key(key, indexes.len())],
        (None, None) => indexes[NEXT_PARTITION.fetch_add(1, Ordering::Relaxed) % indexes.len()],
    };
    let headers: Vec<(String, Bytes)> = produce.headers.into_iter().map(|(name, value)| (name, Bytes::from(value.into_bytes()))).collect();
    let timestamp = now_millis();
    let batch = records::encode(key, value, &headers, timestamp)?;
    let offset = cluster.produce(&topic, partition, batch, control)?;
    let mut table = Table::new(&[("topic", Ty::Text), ("partition", Ty::Int), ("offset", Ty::Long), ("timestamp", Ty::Time)]);
    table.rows.push(vec![Cell::text(&topic.name), Cell::Int(i64::from(partition)), Cell::Int(offset), Cell::Int(timestamp)]);
    Ok(Outcome::of(table))
}

fn change(cluster: &mut Cluster, command: Command, control: &Control<'_>) -> Result<Outcome, BackendError> {
    match command {
        Command::Produce(command) => produce(cluster, command, control),
        Command::CreateTopic { name, partitions, replication, configs } => {
            valid_topic(&name)?;
            cluster.create_topic(&name, partitions.unwrap_or(1), replication.unwrap_or(-1), &configs, control)?;
            // The brokers learn of the topic a moment after the controller made it: a listing that
            // follows shows it, and a produce finds its leaders.
            settle(cluster, &name, true, control)?;
            Ok(Outcome::of(Table::result([format!("created topic `{name}`")])))
        }
        Command::AddPartitions { name, total } => {
            let (_, topic) = cluster.topic_meta(&name, control)?;
            if usize::try_from(total).is_ok_and(|total| total <= topic.partitions.len()) {
                return Err(bad(format!("topic `{name}` has {} partitions: the new number must be larger (partitions are never removed)", topic.partitions.len())));
            }
            cluster.add_partitions(&name, total, control)?;
            let wanted = usize::try_from(total).unwrap_or(usize::MAX);
            wait_until(control, |control| {
                Ok(cluster.topic_meta(&name, control).is_ok_and(|(_, topic)| topic.partitions.len() >= wanted && topic.partitions.iter().all(|partition| partition.leader >= 0)))
            })?;
            Ok(Outcome::of(Table::result([format!("topic `{name}` has {total} partitions")])))
        }
        Command::AlterConfigs { name, changes } => {
            cluster.topic_meta(&name, control)?;
            cluster.alter_topic_configs(&name, &changes, control)?;
            Ok(Outcome::of(Table::result([format!("changed {} config(s) of topic `{name}`", changes.len())])))
        }
        Command::DeleteTopic(name) => {
            cluster.topic_meta(&name, control)?;
            cluster.delete_topic(&name, control)?;
            settle(cluster, &name, false, control)?;
            Ok(Outcome::of(Table::result([format!("deleted topic `{name}`")])))
        }
        Command::DeleteGroup(name) => {
            cluster.metadata(Some(&[]), control)?;
            cluster.delete_group(&name, control)?;
            Ok(Outcome::of(Table::result([format!("deleted group `{name}`")])))
        }
        Command::ResetOffsets { group, topic, partition, to } => reset(cluster, &group, &topic, partition, &to, control),
        _ => Err(bad("this command reads: it is not a change")),
    }
}

/// How long a command waits for the metadata to show what it changed (the brokers learn of it
/// from the controller a moment later).
const SETTLE: std::time::Duration = std::time::Duration::from_secs(10);

fn wait_until(control: &Control<'_>, mut done: impl FnMut(&Control<'_>) -> Result<bool, BackendError>) -> Result<(), BackendError> {
    let deadline = std::time::Instant::now() + SETTLE;
    while !done(control)? && std::time::Instant::now() < deadline {
        control.check()?;
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Ok(())
}

/// Waits until topic `name` is listed with all its leaders (`present`) or is gone.
fn settle(cluster: &mut Cluster, name: &str, present: bool, control: &Control<'_>) -> Result<(), BackendError> {
    wait_until(control, |control| {
        let found = cluster.topic_meta(name, control);
        Ok(if present {
            found.is_ok_and(|(_, topic)| !topic.partitions.is_empty() && topic.partitions.iter().all(|partition| partition.leader >= 0))
        } else {
            found.is_err()
        })
    })
}

fn reset(
    cluster: &mut Cluster,
    group: &str,
    topic: &str,
    partition: Option<i32>,
    to: &ResetTo,
    control: &Control<'_>,
) -> Result<Outcome, BackendError> {
    let (_, meta) = cluster.topic_meta(topic, control)?;
    cluster.metadata(Some(&[]), control)?;
    // The coordinator takes a commit that is no member's only while the group has no member. `Dead` is a group that does not exist
    // (`describe_group` asks the new protocol too before it says so): its first commit makes it.
    let described = cluster.describe_group(group, control)?;
    if !matches!(described.state.as_str(), "Empty" | "Dead") {
        return Err(BackendError::with_code(
            "kafka.group_not_empty",
            format!(
                "group `{group}` is {} with {} member(s): offsets can only be reset while the group is empty, so stop its consumers first",
                described.state,
                described.members.len()
            ),
        ));
    }
    let indexes: Vec<i32> = match partition {
        Some(partition) if meta.partitions.iter().any(|candidate| candidate.index == partition) => vec![partition],
        Some(partition) => return Err(bad(format!("topic `{topic}` has no partition {partition}"))),
        None => {
            let mut all: Vec<i32> = meta.partitions.iter().map(|partition| partition.index).collect();
            all.sort_unstable();
            all
        }
    };
    let low = cluster.list_offsets(&meta, &indexes, -2, control)?;
    let high = cluster.list_offsets(&meta, &indexes, -1, control)?;
    let mut targets = BTreeMap::new();
    match to {
        ResetTo::Earliest => targets.clone_from(&low),
        ResetTo::Latest => targets.clone_from(&high),
        ResetTo::Offset(offset) => {
            for index in &indexes {
                let (earliest, latest) = (offset_of(&low, *index, "earliest")?, offset_of(&high, *index, "latest")?);
                if *offset < earliest || *offset > latest {
                    return Err(bad(format!("offset {offset} is outside partition {index} of `{topic}`, which holds {earliest} to {latest}")));
                }
                targets.insert(*index, *offset);
            }
        }
        ResetTo::Timestamp(millis) => {
            let found = cluster.list_offsets(&meta, &indexes, *millis, control)?;
            for index in &indexes {
                let offset = offset_of(&found, *index, "timestamp")?;
                targets.insert(*index, if offset < 0 { offset_of(&high, *index, "latest")? } else { offset });
            }
        }
    }
    let before = cluster.committed(group, control)?;
    let offsets: Vec<(String, i32, i64)> = targets.iter().map(|(index, offset)| (topic.to_owned(), *index, *offset)).collect();
    cluster.commit(group, &offsets, control)?;
    let mut table = Table::new(&[("topic", Ty::Text), ("partition", Ty::Int), ("before", Ty::Long), ("after", Ty::Long)]);
    for (index, offset) in targets {
        let before = before.iter().find(|(t, p, _)| t == topic && *p == index).map(|(_, _, offset)| *offset);
        table.rows.push(vec![Cell::text(topic), Cell::Int(i64::from(index)), before.map_or(Cell::Null, Cell::Int), Cell::Int(offset)]);
    }
    Ok(Outcome::of(table))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topic_names_follow_kafkas_rule() {
        for good in ["orders", "a.b_c-d", "A1", &"x".repeat(249)] {
            assert!(valid_topic(good).is_ok(), "{good}");
        }
        for bad in ["", ".", "..", "a b", "a/b", "ü", &"x".repeat(250)] {
            assert!(valid_topic(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_listing_is_cut_to_the_page_and_says_whether_more_follow() {
        let mut table = Table::new(&[("n", Ty::Int)]);
        table.rows = (0..10).map(|n| vec![Cell::Int(n)]).collect();
        let options = Options { offset: 3, limit: 4, show_internal: false };
        let page = Outcome::paged(table, &options);
        assert_eq!(page.table.rows.len(), 4);
        assert_eq!(page.table.rows[0], vec![Cell::Int(3)]);
        assert!(page.truncated);
        assert_eq!(page.total, Some(10));
        let mut table = Table::new(&[("n", Ty::Int)]);
        table.rows = (0..10).map(|n| vec![Cell::Int(n)]).collect();
        let last = Outcome::paged(table, &Options { offset: 8, limit: 4, show_internal: false });
        assert_eq!((last.table.rows.len(), last.truncated), (2, false));
    }

    #[test]
    fn config_sources_have_names() {
        assert_eq!(source_name(1), "DYNAMIC_TOPIC_CONFIG");
        assert_eq!(source_name(5), "DEFAULT_CONFIG");
        assert_eq!(source_name(99), "UNKNOWN");
    }

    #[test]
    fn partition_and_assignment_texts() {
        assert_eq!(join(&[1, 2, 3]), "1,2,3");
        assert_eq!(assignment_text(&[("a".into(), vec![0, 1]), ("b".into(), vec![2])]), "a[0,1]; b[2]");
    }

    fn message(partition: i32, offset: i64, timestamp: i64, value: &str) -> Message {
        Message { partition, offset, timestamp, key: None, value: Some(Bytes::from(value.to_owned())), headers: Vec::new() }
    }

    #[test]
    fn the_page_keeps_only_the_messages_it_can_show_from_all_partitions_together() {
        // Three partitions of 100 messages each, one page of 5 wants 6: memory is 6 messages, not 300.
        let mut oldest = Keep::new(6, false);
        let mut newest = Keep::new(6, true);
        for partition in 0..3 {
            for offset in 0..100 {
                for keep in [&mut oldest, &mut newest] {
                    keep.push(message(partition, offset, i64::from(partition) + offset * 10, "v")).unwrap();
                }
            }
        }
        assert_eq!((oldest.heap.len(), newest.heap.len()), (6, 6));
        let key = |messages: Vec<Message>| messages.into_iter().map(|m| (m.timestamp, m.partition, m.offset)).collect::<Vec<_>>();
        assert_eq!(key(oldest.into_sorted()), [(0, 0, 0), (1, 1, 0), (2, 2, 0), (10, 0, 1), (11, 1, 1), (12, 2, 1)]);
        assert_eq!(key(newest.into_sorted()), [(992, 2, 99), (991, 1, 99), (990, 0, 99), (982, 2, 98), (981, 1, 98), (980, 0, 98)]);
        // Equal times are told apart by partition and offset, and the oldest time and offset do not overflow the ranking.
        let mut keep = Keep::new(2, true);
        for (partition, offset, time) in [(0, 0, i64::MIN), (1, 0, i64::MIN), (0, 1, i64::MAX), (0, 2, i64::MAX)] {
            keep.push(message(partition, offset, time, "v")).unwrap();
        }
        assert_eq!(key(keep.into_sorted()), [(i64::MAX, 0, 2), (i64::MAX, 0, 1)]);
    }

    #[test]
    fn a_kept_message_owns_its_bytes_so_the_frame_it_came_from_can_be_freed() {
        let frame = Bytes::from(vec![7u8; 1 << 20]);
        let (first, second) = (frame.slice(10..20), frame.slice(100..130));
        let mut keep = Keep::new(4, false);
        keep.push(Message { partition: 0, offset: 0, timestamp: 0, key: Some(first.clone()), value: Some(second.clone()), headers: vec![("h".into(), Some(first.clone()))] }).unwrap();
        let kept = keep.into_sorted().remove(0);
        let (key, value) = (kept.key.unwrap(), kept.value.unwrap());
        assert_eq!((&key[..], &value[..]), (&first[..], &second[..]));
        // Not slices of the frame: other storage, equal in content.
        let inside = |bytes: &Bytes| frame.as_ptr() <= bytes.as_ptr() && bytes.as_ptr() < frame.as_ptr().wrapping_add(frame.len());
        assert!(!inside(&key) && !inside(&value) && !inside(kept.headers[0].1.as_ref().unwrap()));
    }

    #[test]
    fn what_the_page_keeps_is_counted_with_its_overhead_and_given_back_when_it_drops() {
        let mut keep = Keep::new(2, false);
        keep.push(message(0, 0, 0, "ab")).unwrap();
        assert_eq!(keep.bytes, MESSAGE_OVERHEAD + 2);
        keep.push(message(0, 1, 1, "cd")).unwrap();
        // A message that ranks last is not kept and costs nothing; a better one pushes the last out.
        keep.push(message(0, 2, 5, "ef")).unwrap();
        assert_eq!(keep.bytes, 2 * (MESSAGE_OVERHEAD + 2));
        keep.push(message(0, 3, 0, "gh-longer")).unwrap();
        assert_eq!(keep.bytes, MESSAGE_OVERHEAD + 2 + MESSAGE_OVERHEAD + 9);
        // The overhead is part of the bytes: many tiny messages are refused too, where the payloads alone would not add up to the limit.
        let tiny = Message { partition: 0, offset: 0, timestamp: 0, key: None, value: None, headers: Vec::new() };
        assert!(weigh(&tiny) >= MESSAGE_OVERHEAD);
        let mut keep = Keep::new(usize::MAX, false);
        keep.bytes = KEEP_BYTES - MESSAGE_OVERHEAD;
        let error = keep.push(tiny).and_then(|()| keep.push(message(1, 1, 1, "x"))).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("query.reply_too_large"));
    }

    #[test]
    fn a_listing_that_leaves_a_partition_out_is_a_protocol_error_not_a_panic() {
        let mut offsets = BTreeMap::new();
        offsets.insert(0, 5);
        let error = offset_of(&offsets, 1, "latest").unwrap_err();
        assert_eq!(error.code.as_deref(), Some("connect.protocol"));
        assert!(error.message.contains("partition 1"), "{}", error.message);
        assert_eq!(offset_of(&offsets, 0, "latest").unwrap(), 5);
    }
}
