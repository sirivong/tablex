//! The commands of the language (`engine_driver_kit::kafka`) run against a cluster: each one
//! answers with a table (a message browser, a list of topics, groups or brokers, the lag of a
//! group, or a line saying what a change did).
//!
//! * **Paging**: the host asks for `limit` rows after `offset`. A listing is cut here; a message
//!   browser merges the partitions from the end the order starts at (`merge`), so a deep page
//!   costs what the pages before it do. No page lies deeper than [`MAX_WINDOW`] messages or looks
//!   at more than [`SCAN_BUDGET`] bytes; a read that cannot finish returns a short page that says
//!   more follows.
//! * **Order**: newest first (`FROM NEWEST`, the default), otherwise oldest first; a partition is
//!   in offset order and the partitions interleave by their timestamps (`merge`).
//! * **Later pages** cut the offsets the first page of the same command listed ([`Kept`]). The
//!   connection keys them by the command alone, so two tabs running one command share the ranges
//!   of the newest first page; and compaction between pages can still shift rows.
//! * **Nothing is committed**: messages are fetched directly, no consumer group is joined and no
//!   offset is stored.

use crate::cluster::{Cluster, Fetched, Metadata, TopicMeta, RESOURCE_BROKER, RESOURCE_TOPIC};
use crate::merge::{self, Log, Page, Query, Range, Stop};
use crate::records::{self, Shape};
use crate::table::{Cell, Table, Ty};
use crate::wire::{is_outcome_unknown, Control};
use bytes::Bytes;
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::kafka::{Command, Consume, Produce, ResetTo, Resource, Start};
use engine_driver_kit::BackendError;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The deepest message a page may reach.
pub(crate) const MAX_WINDOW: usize = 100_001;
/// The most bytes of records one request looks at, matching or not.
const SCAN_BUDGET: usize = 256 * 1024 * 1024;
const _: () = assert!(SCAN_BUDGET <= 256 * 1024 * 1024);
/// The most bytes of records one page holds.
const KEEP_BYTES: usize = 256 * 1024 * 1024;
/// The most records one request keeps a place for at once: a deep page of a wide topic of small records would take millions.
const QUEUE_PLACES: usize = 256 * 1024;
/// The most bytes of fetches one request keeps for records waiting their turn.
const HOLD_BYTES: usize = 64 * 1024 * 1024;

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
/// The same answer to a change may come after it was done, and says so.
fn moving(error: &BackendError) -> bool {
    !is_outcome_unknown(error) && matches!(
        error.code.as_deref(),
        Some(
            "kafka.not_leader_or_follower"
                | "kafka.leader_not_available"
                // A leader just elected whose high watermark has not caught up: what ListOffsets answers meanwhile.
                | "kafka.offset_not_available"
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
        cluster.begin_command();
        match run_once(cluster, command.clone(), options, control) {
            // Once a change was sent the command is not run again, whatever it answered: only the lookups before it are retried.
            Err(error) if moving(&error) && !cluster.changed() && tries < MOVING_TRIES => {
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
    let (groups, partial) = cluster.list_groups(&metadata, control)?;
    let mut table = Table::new(&[("group_id", Ty::Text), ("state", Ty::Text), ("protocol_type", Ty::Text)]);
    for (id, protocol_type, state) in groups {
        table.rows.push(vec![Cell::Text(id), Cell::Text(state), Cell::Text(protocol_type)]);
    }
    let mut outcome = Outcome::paged(table, options);
    // The groups of a broker that did not answer are missing: the host shows the short page as cut off.
    outcome.truncated |= partial;
    if partial {
        outcome.total = None;
    }
    Ok(outcome)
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
    let topic = led_topic(cluster, name, |_| true, control)?;
    // A partition without a leader has no offsets to ask for: its cells are empty.
    let indexes: Vec<i32> = leaders(&topic).into_iter().collect();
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
            low.zip(high).map_or(Cell::Null, |(low, high)| Cell::Int(high.saturating_sub(low).max(0))),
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
    // `Dead` with nothing committed is no group at all: an empty total would read as a group that keeps up.
    if group.state == "Dead" && committed.is_empty() {
        return Err(BackendError::with_code("kafka.group_id_not_found", format!("group `{name}` does not exist")));
    }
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
    // Some partition has no leader, so its end (and with it the total) cannot be told.
    let mut leaderless = false;
    for topic in topics {
        let meta = match led_topic(cluster, topic, |partition| partitions.contains(&(topic.clone(), partition)), control) {
            Ok(found) => found,
            // A topic that was deleted while the group still holds offsets for it.
            Err(error) if error.code.as_deref() == Some("kafka.unknown_topic_or_partition") => continue,
            Err(error) => return Err(error),
        };
        let wanted: Vec<i32> = partitions.iter().filter(|(candidate, _)| candidate == topic).map(|(_, partition)| *partition).collect();
        let led = leaders(&meta);
        leaderless |= wanted.iter().any(|partition| !led.contains(partition) && meta.partitions.iter().any(|candidate| candidate.index == *partition));
        let known: Vec<i32> = wanted.into_iter().filter(|partition| led.contains(partition)).collect();
        for (partition, offset) in cluster.list_offsets(&meta, &known, -1, control)? {
            ends.insert((topic.clone(), partition), offset);
        }
    }
    let mut total = 0i64;
    for (topic, partition) in &partitions {
        let committed = committed.iter().find(|(t, p, _)| t == topic && p == partition).map(|(_, _, offset)| *offset);
        let end = ends.get(&(topic.clone(), *partition)).copied();
        let lag = committed.zip(end).map(|(committed, end)| end.saturating_sub(committed).max(0));
        total = total.saturating_add(lag.unwrap_or(0));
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
    let total = if leaderless { Cell::Null } else { Cell::Int(total) };
    table.rows.push(vec![Cell::text("(total)"), Cell::Null, Cell::Null, Cell::Null, total, Cell::Null]);
    Ok(Outcome::paged(table, options))
}

/// The offset a ListOffsets answer holds for `partition`: a reply that leaves one out is a broker that does not follow the protocol.
fn offset_of(offsets: &BTreeMap<i32, i64>, partition: i32, what: &str) -> Result<i64, BackendError> {
    offsets
        .get(&partition)
        .copied()
        .ok_or_else(|| BackendError::with_code("connect.protocol", format!("the broker's {what} offsets do not hold partition {partition}")))
}

/// How often a topic with a partition that has no leader is asked about again before it is read without it.
const LEADER_TRIES: usize = 4;

/// The topic, after waiting a moment for every partition `asked` about to have a leader (an election just after a broker stopped).
fn led_topic(cluster: &mut Cluster, name: &str, asked: impl Fn(i32) -> bool, control: &Control<'_>) -> Result<TopicMeta, BackendError> {
    let mut tries = 0;
    loop {
        let (_, topic) = cluster.topic_meta(name, control)?;
        if tries == LEADER_TRIES || topic.partitions.iter().all(|partition| partition.leader >= 0 || !asked(partition.index)) {
            return Ok(topic);
        }
        tries += 1;
        control.check()?;
        std::thread::sleep(MOVING_PAUSE);
    }
}

/// How many commands of a connection keep the ranges their first page read, the least lately used going first. A range is some
/// 24 bytes a partition: 64 commands on topics of a thousand partitions are under 2 MiB.
const KEPT_PAGES: usize = 64;

/// What the first page of a CONSUME read, so that the pages after it cut the same list: the offsets listed anew would take in what
/// arrived since, which can move whole partitions in the order.
#[derive(Debug, Clone)]
pub(crate) struct Kept {
    consume: Consume,
    ranges: Vec<Range>,
    /// A partition that was left out for want of a leader.
    leaderless: Option<i32>,
}

/// The ranges kept for `consume`, which a later page is using: they move to the front, so paging keeps them.
fn used_again(kept: &mut VecDeque<Kept>, consume: &Consume) -> Option<Kept> {
    let at = kept.iter().position(|kept| kept.consume == *consume)?;
    let entry = kept.remove(at)?;
    kept.push_front(entry.clone());
    Some(entry)
}

struct ClusterLog<'a> {
    cluster: &'a mut Cluster,
    topic: &'a TopicMeta,
    control: &'a Control<'a>,
}

impl Log for ClusterLog<'_> {
    fn fetch(&mut self, partition: i32, offset: i64, floor: i64, max_bytes: i32) -> Result<Fetched, BackendError> {
        self.cluster.fetch(self.topic, partition, offset, floor, max_bytes, self.control)
    }

    fn earliest(&mut self, partition: i32) -> Result<i64, BackendError> {
        let low = self.cluster.list_offsets(self.topic, &[partition], -2, self.control)?;
        offset_of(&low, partition, "earliest")
    }
}

/// The page a message browser shows of what the merge read. A read that stopped early, or a partition that could not be read
/// (`leaderless`), makes it say that more follows, so the list never ends as if it were whole: the host shows the short page at its
/// end as cut off, and a page asked for past the end is the error. With nothing at all to show it is an error that says why.
fn finish(mut page: Page, leaderless: Option<i32>, offset: usize) -> Result<Page, BackendError> {
    let why = match (page.stopped, leaderless) {
        (Some(Stop::PageBytes), _) if page.messages.is_empty() => {
            return Err(BackendError::with_code(
                "query.reply_too_large",
                "the messages are too large to show: narrow the range with PARTITION, FROM or FILTER",
            ));
        }
        (Some(Stop::Budget), _) => format!(
            "it looked at the {} MiB one request reads: narrow it with PARTITION, FROM OFFSET or TIMESTAMP, or FILTER",
            SCAN_BUDGET / 1024 / 1024
        ),
        (Some(Stop::NoData(partition)), _) => format!("the broker returned nothing of partition {partition} before the end of its log: try again"),
        (Some(Stop::Removed(partition)), _) => {
            format!("messages of partition {partition} that the list holds were removed since the first page (retention): run the command again")
        }
        (_, Some(partition)) => format!("partition {partition} has no leader and the others hold no message to show"),
        (Some(Stop::PageBytes), None) => {
            page.more = true;
            return Ok(page);
        }
        (None, None) => return Ok(page),
    };
    if page.messages.is_empty() {
        // Past the first page this keeps the page that is shown.
        let code = if offset > 0 { codes::QUERY_NOT_PAGEABLE } else { "kafka.read_stopped_early" };
        return Err(BackendError::with_code(code, format!("the read stopped early: {why}")));
    }
    page.more = true;
    Ok(page)
}

fn consume_messages(cluster: &mut Cluster, consume: &Consume, options: &Options, control: &Control<'_>) -> Result<Outcome, BackendError> {
    let kept = (options.offset > 0).then(|| used_again(&mut cluster.kept, consume)).flatten();
    // A later page waits for the partitions of its ranges: one that was left out before does not hold it up.
    let asked = |partition| match &kept {
        Some(kept) => kept.ranges.iter().any(|range| range.partition == partition),
        None => consume.partition.is_none_or(|one| one == partition),
    };
    let topic = led_topic(cluster, &consume.topic, asked, control)?;
    if let Some(partition) = consume.partition {
        if !topic.partitions.iter().any(|candidate| candidate.index == partition) {
            return Err(bad(format!("topic `{}` has no partition {partition} (it has {})", topic.name, topic.partitions.len())));
        }
    }
    let want = options.offset.saturating_add(options.limit).saturating_add(1);
    if want > MAX_WINDOW {
        return Err(not_pageable(format!(
            "page {} is deeper than the {MAX_WINDOW} messages one request reads: start nearer with FROM OFFSET or FROM TIMESTAMP, or narrow with PARTITION or FILTER",
            options.offset / options.limit.max(1) + 1
        )));
    }
    let fixed = kept.is_some();
    let Kept { ranges, leaderless, .. } = match kept {
        Some(kept) => {
            let led = leaders(&topic);
            if let Some(range) = kept.ranges.iter().find(|range| !led.contains(&range.partition)) {
                return Err(not_pageable(format!(
                    "partition {} of `{}` lost its leader since the first page: run the command again",
                    range.partition, topic.name
                )));
            }
            kept
        }
        None => {
            let listed = list_ranges(cluster, &topic, consume, control)?;
            cluster.kept.retain(|kept| kept.consume != *consume);
            cluster.kept.push_front(listed.clone());
            cluster.kept.truncate(KEPT_PAGES);
            listed
        }
    };
    let total = ranges.iter().fold(0u64, |total, range| total.saturating_add(range.to.saturating_sub(range.from).max(0) as u64));
    let filter = consume.filter.as_deref().map(str::to_lowercase);
    let query = Query {
        newest: consume.start == Start::Newest,
        filter: filter.as_deref(),
        skip: options.offset,
        take: options.limit,
        budget: SCAN_BUDGET,
        page_bytes: KEEP_BYTES,
        hold_bytes: HOLD_BYTES,
        places: QUEUE_PLACES,
        fixed,
    };
    let page = merge::read(&mut ClusterLog { cluster, topic: &topic, control }, &ranges, &query, control)?;
    let page = finish(page, leaderless, options.offset)?;
    // A filter or a missing partition hides how many messages there are.
    let total = (consume.filter.is_none() && leaderless.is_none()).then_some(total);
    let mut table = Table::new(&[
        ("partition", Ty::Int),
        ("offset", Ty::Long),
        ("timestamp", Ty::Time),
        ("key", Ty::Text),
        ("value", Ty::Text),
        ("headers", Ty::Text),
    ]);
    let mut shapes = Vec::new();
    for message in page.messages {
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
    Ok(Outcome { table, truncated: page.more, total, shapes: Some(shapes) })
}

/// The offsets a CONSUME reads of each partition it asks for that has a leader.
fn list_ranges(cluster: &mut Cluster, topic: &TopicMeta, consume: &Consume, control: &Control<'_>) -> Result<Kept, BackendError> {
    let mut partitions: Vec<i32> = match consume.partition {
        Some(partition) => vec![partition],
        None => topic.partitions.iter().map(|partition| partition.index).collect(),
    };
    partitions.sort_unstable();
    let led = leaders(topic);
    let leaderless = partitions.iter().copied().find(|partition| !led.contains(partition));
    partitions.retain(|partition| led.contains(partition));
    // Its own code, not Kafka's `leader_not_available`: it was waited for already, the command is not to be run again for it.
    if let (Some(partition), true) = (leaderless, partitions.is_empty()) {
        return Err(BackendError::with_code("kafka.partition_offline", format!("partition {partition} of `{}` has no leader", topic.name)).retryable());
    }
    let low = cluster.list_offsets(topic, &partitions, -2, control)?;
    let high = cluster.list_offsets(topic, &partitions, -1, control)?;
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
            let found = cluster.list_offsets(topic, &partitions, *millis, control)?;
            for partition in &partitions {
                let offset = offset_of(&found, *partition, "timestamp")?;
                // -1: no message at or after the time.
                starts.insert(*partition, if offset < 0 { offset_of(&high, *partition, "latest")? } else { offset });
            }
        }
    }
    let ranges = partitions
        .iter()
        .map(|&partition| Ok(Range { partition, from: offset_of(&starts, partition, "start")?, to: offset_of(&high, partition, "latest")? }))
        .collect::<Result<_, BackendError>>()?;
    Ok(Kept { consume: consume.clone(), ranges, leaderless })
}

/// The partitions of `topic` that have a leader.
fn leaders(topic: &TopicMeta) -> BTreeSet<i32> {
    topic.partitions.iter().filter(|partition| partition.leader >= 0).map(|partition| partition.index).collect()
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
    // Asked of the leader first. One that is not ready (a topic just made, a leader just moved) refuses here, where nothing was sent
    // and asking again is safe; the same answer to the record itself would leave open whether it was written.
    cluster.list_offsets(&topic, &[partition], -1, control)?;
    let headers: Vec<(String, Bytes)> = produce.headers.into_iter().map(|(name, value)| (name, Bytes::from(value.into_bytes()))).collect();
    let timestamp = now_millis();
    let batch = records::encode(key, value, &headers, timestamp)?;
    let (offset, appended) = cluster.produce(&topic, partition, batch, control)?;
    // A topic stamped on append (`LogAppendTime`) keeps the broker's time, not the one sent.
    let timestamp = appended.unwrap_or(timestamp);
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
            // follows shows it, and a produce finds its leaders. The topic is made: a cancel of the wait does not undo that.
            let _ = settle(cluster, &name, true, control);
            Ok(Outcome::of(Table::result([format!("created topic `{name}`")])))
        }
        Command::AddPartitions { name, total } => {
            let (_, topic) = cluster.topic_meta(&name, control)?;
            if usize::try_from(total).is_ok_and(|total| total <= topic.partitions.len()) {
                return Err(bad(format!("topic `{name}` has {} partitions: the new number must be larger (partitions are never removed)", topic.partitions.len())));
            }
            cluster.add_partitions(&name, total, control)?;
            let wanted = usize::try_from(total).unwrap_or(usize::MAX);
            let _ = wait_until(control, |control| {
                Ok(cluster.topic_meta(&name, control).is_ok_and(|(_, topic)| topic.partitions.len() >= wanted && topic.partitions.iter().all(|partition| partition.leader >= 0)))
            });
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
            let _ = settle(cluster, &name, false, control);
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

    #[test]
    fn a_read_that_stopped_early_says_more_follows_and_with_nothing_to_show_says_why() {
        let page = |messages: usize, more: bool, stopped| Page {
            messages: (0..messages).map(|offset| records::Message { partition: 0, offset: offset as i64, timestamp: 0, key: None, value: None, headers: Vec::new() }).collect(),
            more,
            stopped,
            peak_held: 0,
            peak_slots: 0,
        };
        // A full read is as the merge said.
        assert!(!finish(page(2, false, None), None, 0).unwrap().more);
        // Stopped with rows, or a partition missing with rows: the rows, and more follows.
        assert!(finish(page(2, false, Some(Stop::Budget)), None, 0).unwrap().more);
        assert!(finish(page(2, false, None), Some(3), 0).unwrap().more);
        for (stopped, leaderless, says) in [(Some(Stop::Budget), None, "256 MiB"), (Some(Stop::NoData(4)), None, "partition 4"), (None, Some(3), "partition 3 has no leader")] {
            let error = finish(page(0, false, stopped), leaderless, 0).err().unwrap();
            assert_eq!(error.code.as_deref(), Some("kafka.read_stopped_early"));
            assert!(error.message.contains(says), "{}", error.message);
            // Past the first page the host keeps the page it shows.
            assert_eq!(finish(page(0, false, stopped), leaderless, 200).err().unwrap().code.as_deref(), Some(codes::QUERY_NOT_PAGEABLE));
        }
        assert_eq!(finish(page(0, false, Some(Stop::PageBytes)), None, 0).err().unwrap().code.as_deref(), Some("query.reply_too_large"));
        assert!(finish(page(1, false, Some(Stop::PageBytes)), None, 0).unwrap().more);
        // The end of the list: nothing to show, and no error.
        assert!(finish(page(0, false, None), None, 400).unwrap().messages.is_empty());
    }

    /// A broker whose topic `t` has partition 0 led, holding 3 messages, and partition 1 without a leader. Group `g` has committed
    /// offset 1 of partition 0 and offset 2 of partition 1.
    fn half_led() -> crate::fake::Fake {
        use crate::fake::{api_versions, name, reply, serve, Answer};
        use kafka_protocol::messages::consumer_group_describe_response::DescribedGroup as NewGroup;
        use kafka_protocol::messages::describe_groups_response::DescribedGroup;
        use kafka_protocol::messages::fetch_response::{FetchableTopicResponse, PartitionData};
        use kafka_protocol::messages::list_offsets_response::{ListOffsetsPartitionResponse, ListOffsetsTopicResponse};
        use kafka_protocol::messages::metadata_response::{MetadataResponseBroker, MetadataResponsePartition, MetadataResponseTopic};
        use kafka_protocol::messages::offset_fetch_response::{OffsetFetchResponsePartition, OffsetFetchResponseTopic};
        use kafka_protocol::messages::{
            ApiKey, BrokerId, ConsumerGroupDescribeResponse, DescribeGroupsResponse, FetchResponse, FindCoordinatorResponse, ListOffsetsRequest,
            ListOffsetsResponse, MetadataResponse, OffsetFetchResponse, TopicName,
        };
        // Three records in three batches, at offsets 0 to 2.
        let mut log = bytes::BytesMut::new();
        for offset in 0..3i64 {
            let mut batch = bytes::BytesMut::from(&records::encode(None, Some(bytes::Bytes::from(format!("v{offset}"))), &[], offset).unwrap()[..]);
            batch[0..8].copy_from_slice(&offset.to_be_bytes());
            log.extend_from_slice(&batch);
        }
        let log = log.freeze();
        serve(move |seen, port| match seen.api {
            ApiKey::ApiVersions => Answer::Reply(api_versions(seen.version)),
            ApiKey::Metadata => {
                let broker = MetadataResponseBroker::default().with_node_id(BrokerId(1)).with_host(name("127.0.0.1")).with_port(i32::from(port));
                let partitions = [(0, 1), (1, -1)]
                    .map(|(index, leader)| MetadataResponsePartition::default().with_partition_index(index).with_leader_id(BrokerId(leader)))
                    .to_vec();
                let topic = MetadataResponseTopic::default().with_name(Some(TopicName(name("t")))).with_partitions(partitions);
                reply(&MetadataResponse::default().with_brokers(vec![broker]).with_topics(vec![topic]), seen.version)
            }
            ApiKey::Fetch => {
                let partition = PartitionData::default().with_partition_index(0).with_records(Some(log.clone()));
                let topic = FetchableTopicResponse::default().with_topic(TopicName(name("t"))).with_partitions(vec![partition]);
                reply(&FetchResponse::default().with_responses(vec![topic]), seen.version)
            }
            ApiKey::ListOffsets => {
                let asked: ListOffsetsRequest = seen.request();
                let offset = if asked.topics[0].partitions[0].timestamp == -2 { 0 } else { 3 };
                let partition = ListOffsetsPartitionResponse::default().with_partition_index(0).with_offset(offset);
                let topic = ListOffsetsTopicResponse::default().with_name(TopicName(name("t"))).with_partitions(vec![partition]);
                reply(&ListOffsetsResponse::default().with_topics(vec![topic]), seen.version)
            }
            ApiKey::FindCoordinator => {
                reply(&FindCoordinatorResponse::default().with_node_id(BrokerId(1)).with_host(name("127.0.0.1")).with_port(i32::from(port)), seen.version)
            }
            // Not a group of the new protocol.
            ApiKey::ConsumerGroupDescribe => reply(&ConsumerGroupDescribeResponse::default().with_groups(vec![NewGroup::default().with_error_code(69)]), seen.version),
            ApiKey::DescribeGroups => {
                reply(&DescribeGroupsResponse::default().with_groups(vec![DescribedGroup::default().with_group_state(name("Empty"))]), seen.version)
            }
            ApiKey::OffsetFetch => {
                let partitions = [(0, 1), (1, 2)]
                    .map(|(index, offset)| OffsetFetchResponsePartition::default().with_partition_index(index).with_committed_offset(offset))
                    .to_vec();
                let topic = OffsetFetchResponseTopic::default().with_name(TopicName(name("t"))).with_partitions(partitions);
                reply(&OffsetFetchResponse::default().with_topics(vec![topic]), seen.version)
            }
            other => panic!("not asked here: {other:?}"),
        })
    }

    #[test]
    fn describe_shows_a_partition_without_a_leader_with_empty_offsets() {
        let fake = half_led();
        let config = crate::config::Config::parse(&format!("kafka://127.0.0.1:{}", fake.port)).unwrap();
        let mut cluster = Cluster::new(std::sync::Arc::new(config), None);
        let control = Control { cancelled: &|| false, timeout: std::time::Duration::from_secs(5) };
        let outcome = describe_topic(&mut cluster, "t", &Options { offset: 0, limit: 10, show_internal: false }, &control).unwrap();
        let offsets: Vec<&[Cell]> = outcome.table.rows.iter().map(|row| &row[4..]).collect();
        assert_eq!(offsets, [&[Cell::Int(0), Cell::Int(3), Cell::Int(3)][..], &[Cell::Null, Cell::Null, Cell::Null][..]]);
    }

    #[test]
    fn consume_reads_the_partitions_that_have_a_leader_and_never_ends_as_if_that_were_all() {
        let fake = half_led();
        let text = "CONSUME t FROM OLDEST";
        // As many rows as asked, and exactly as many as there are: all of them, and more is said to follow.
        for limit in [1, 3, 10] {
            let config = crate::config::Config::parse(&format!("kafka://127.0.0.1:{}", fake.port)).unwrap();
            let mut cluster = Cluster::new(std::sync::Arc::new(config), None);
            let control = Control { cancelled: &|| false, timeout: std::time::Duration::from_secs(5) };
            let options = Options { offset: 0, limit, show_internal: false };
            let outcome = run(&mut cluster, engine_driver_kit::kafka::parse(text).unwrap(), &options, &control).unwrap();
            let offsets: Vec<&Cell> = outcome.table.rows.iter().map(|row| &row[1]).collect();
            assert_eq!(offsets, [&Cell::Int(0), &Cell::Int(1), &Cell::Int(2)][..limit.min(3)].to_vec(), "limit {limit}");
            // No count of a topic that was not all read.
            assert_eq!((outcome.truncated, outcome.total), (true, None), "limit {limit}");
        }
        // Past the end of what can be read it is the error.
        let config = crate::config::Config::parse(&format!("kafka://127.0.0.1:{}", fake.port)).unwrap();
        let mut cluster = Cluster::new(std::sync::Arc::new(config), None);
        let control = Control { cancelled: &|| false, timeout: std::time::Duration::from_secs(5) };
        let past = Options { offset: 3, limit: 3, show_internal: false };
        let error = run(&mut cluster, engine_driver_kit::kafka::parse(text).unwrap(), &past, &control).err().unwrap();
        assert_eq!(error.code.as_deref(), Some(codes::QUERY_NOT_PAGEABLE));
        assert!(error.message.contains("partition 1 has no leader"), "{}", error.message);
    }

    /// A broker whose one partition moves on between requests: every listing of the latest offset finds one more record, and `start`
    /// is where the log begins.
    fn growing(start: std::sync::Arc<std::sync::atomic::AtomicUsize>) -> crate::fake::Fake {
        use crate::fake::{api_versions, metadata, name, reply, serve, Answer};
        use kafka_protocol::messages::fetch_response::{FetchableTopicResponse, PartitionData};
        use kafka_protocol::messages::list_offsets_response::{ListOffsetsPartitionResponse, ListOffsetsTopicResponse};
        use kafka_protocol::messages::{ApiKey, FetchRequest, FetchResponse, ListOffsetsRequest, ListOffsetsResponse, TopicName};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let high = AtomicUsize::new(10);
        serve(move |seen, port| match seen.api {
            ApiKey::ApiVersions => Answer::Reply(api_versions(seen.version)),
            ApiKey::Metadata => Answer::Reply(metadata(port, seen.version)),
            ApiKey::ListOffsets => {
                let asked: ListOffsetsRequest = seen.request();
                let offset = match asked.topics[0].partitions[0].timestamp {
                    -2 => start.load(Ordering::Relaxed),
                    _ => high.fetch_add(1, Ordering::Relaxed),
                };
                let partition = ListOffsetsPartitionResponse::default().with_partition_index(0).with_offset(offset as i64);
                let topic = ListOffsetsTopicResponse::default().with_name(TopicName(name("t"))).with_partitions(vec![partition]);
                reply(&ListOffsetsResponse::default().with_topics(vec![topic]), seen.version)
            }
            ApiKey::Fetch => {
                let asked: FetchRequest = seen.request();
                let (from, log_start) = (asked.topics[0].partitions[0].fetch_offset, start.load(Ordering::Relaxed) as i64);
                let mut log = bytes::BytesMut::new();
                for offset in from..high.load(Ordering::Relaxed) as i64 {
                    let mut batch = bytes::BytesMut::from(&records::encode(None, Some(bytes::Bytes::from_static(b"v")), &[], offset).unwrap()[..]);
                    batch[0..8].copy_from_slice(&offset.to_be_bytes());
                    log.extend_from_slice(&batch);
                }
                let partition = if from < log_start {
                    PartitionData::default().with_partition_index(0).with_error_code(1).with_log_start_offset(log_start)
                } else {
                    PartitionData::default().with_partition_index(0).with_log_start_offset(log_start).with_records(Some(log.freeze()))
                };
                let topic = FetchableTopicResponse::default().with_topic(TopicName(name("t"))).with_partitions(vec![partition]);
                reply(&FetchResponse::default().with_responses(vec![topic]), seen.version)
            }
            other => panic!("not asked here: {other:?}"),
        })
    }

    #[test]
    fn the_pages_after_the_first_cut_the_list_the_first_one_read() {
        use kafka_protocol::messages::ApiKey;
        let start = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fake = growing(std::sync::Arc::clone(&start));
        let config = crate::config::Config::parse(&format!("kafka://127.0.0.1:{}", fake.port)).unwrap();
        let mut cluster = Cluster::new(std::sync::Arc::new(config), None);
        let control = Control { cancelled: &|| false, timeout: std::time::Duration::from_secs(5) };
        let mut page = |text: &str, offset| {
            let options = Options { offset, limit: 4, show_internal: false };
            run(&mut cluster, engine_driver_kit::kafka::parse(text).unwrap(), &options, &control)
        };
        let offsets = |outcome: Outcome| outcome.table.rows.iter().map(|row| row[1].clone()).collect::<Vec<_>>();
        let ints = |range: std::ops::Range<i64>| range.rev().map(Cell::Int).collect::<Vec<_>>();
        // The log holds 0..10 for the first page. It grows with every listing, so a listing for page 2 would shift it by one.
        assert_eq!(offsets(page("CONSUME t", 0).unwrap()), ints(6..10));
        assert_eq!(offsets(page("CONSUME t", 4).unwrap()), ints(2..6));
        assert_eq!(fake.count(ApiKey::ListOffsets), 2);
        // Another command lists for itself, and the first page of the same one lists again.
        assert_eq!(offsets(page("CONSUME t PARTITION 0", 4).unwrap()), ints(3..7));
        assert_eq!(offsets(page("CONSUME t", 0).unwrap()), ints(8..12));
        // Retention moves past what the pages hold: said, not skipped.
        start.store(6, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(offsets(page("CONSUME t", 4).unwrap()), ints(6..8), "what is left of the page");
        let error = page("CONSUME t", 8).err().unwrap();
        assert_eq!(error.code.as_deref(), Some(codes::QUERY_NOT_PAGEABLE));
        assert!(error.message.contains("retention"), "{}", error.message);
    }

    #[test]
    fn ranges_that_a_later_page_uses_are_not_the_ones_evicted() {
        use kafka_protocol::messages::ApiKey;
        let fake = growing(Default::default());
        let config = crate::config::Config::parse(&format!("kafka://127.0.0.1:{}", fake.port)).unwrap();
        let mut cluster = Cluster::new(std::sync::Arc::new(config), None);
        let control = Control { cancelled: &|| false, timeout: std::time::Duration::from_secs(5) };
        let mut listed = |text: &str, offset| {
            let before = fake.count(ApiKey::ListOffsets);
            let options = Options { offset, limit: 2, show_internal: false };
            run(&mut cluster, engine_driver_kit::kafka::parse(text).unwrap(), &options, &control).unwrap();
            fake.count(ApiKey::ListOffsets) > before
        };
        listed("CONSUME t", 0);
        listed("CONSUME t FROM OLDEST", 0);
        for n in 0..KEPT_PAGES + 5 {
            listed(&format!("CONSUME t FILTER 'v' FROM OFFSET {n}"), 0);
            if n % 10 == 0 {
                assert!(!listed("CONSUME t", 2), "after {n} other commands: still the first page's ranges");
            }
        }
        assert!(listed("CONSUME t FROM OLDEST", 2), "the one no page used since was evicted");
        assert_eq!(cluster.kept.len(), KEPT_PAGES);
    }

    #[test]
    fn only_the_partitions_asked_for_are_waited_for_and_one_without_a_leader_fails_at_once() {
        use kafka_protocol::messages::ApiKey;
        let fake = half_led();
        command(&fake, "CONSUME t PARTITION 0").unwrap();
        assert_eq!(fake.count(ApiKey::Metadata), 1, "partition 1 was not asked for");
        // Nor is it waited for by the pages after the first, which left it out.
        let fake = half_led();
        let config = crate::config::Config::parse(&format!("kafka://127.0.0.1:{}", fake.port)).unwrap();
        let mut cluster = Cluster::new(std::sync::Arc::new(config), None);
        let control = Control { cancelled: &|| false, timeout: std::time::Duration::from_secs(5) };
        let mut page = |offset| {
            let options = Options { offset, limit: 1, show_internal: false };
            run(&mut cluster, engine_driver_kit::kafka::parse("CONSUME t").unwrap(), &options, &control).unwrap();
            fake.count(ApiKey::Metadata)
        };
        let first = page(0);
        assert_eq!(page(1), first + 1);
        let fake = half_led();
        let started = std::time::Instant::now();
        let error = command(&fake, "CONSUME t PARTITION 1").err().unwrap();
        assert_eq!(error.code.as_deref(), Some("kafka.partition_offline"), "{}", error.message);
        // One wait for a leader, not one for each retry of a moving cluster.
        assert_eq!(fake.count(ApiKey::Metadata), LEADER_TRIES + 1);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
    }

    #[test]
    fn lag_leaves_a_partition_without_a_leader_and_the_total_empty() {
        let fake = half_led();
        let outcome = command(&fake, "LAG g").unwrap();
        let rows: Vec<Vec<Cell>> = outcome.table.rows.iter().map(|row| row[1..5].to_vec()).collect();
        assert_eq!(
            rows,
            [
                vec![Cell::Int(0), Cell::Int(1), Cell::Int(3), Cell::Int(2)],
                vec![Cell::Int(1), Cell::Int(2), Cell::Null, Cell::Null],
                vec![Cell::Null, Cell::Null, Cell::Null, Cell::Null],
            ]
        );
    }

    /// Runs `text` against `fake` as the driver does, the retries of a moving cluster included.
    fn command(fake: &crate::fake::Fake, text: &str) -> Result<Outcome, BackendError> {
        let config = crate::config::Config::parse(&format!("kafka://127.0.0.1:{}", fake.port)).unwrap();
        let mut cluster = Cluster::new(std::sync::Arc::new(config), None);
        let control = Control { cancelled: &|| false, timeout: std::time::Duration::from_secs(5) };
        run(&mut cluster, engine_driver_kit::kafka::parse(text).unwrap(), &Options { offset: 0, limit: 10, show_internal: false }, &control)
    }

    /// The answer of a leader for the end of partition 0 of `t`, `code` when it is not ready.
    fn end_offset(code: i16, version: i16) -> crate::fake::Answer {
        use crate::fake::{name, reply};
        use kafka_protocol::messages::list_offsets_response::{ListOffsetsPartitionResponse, ListOffsetsTopicResponse};
        use kafka_protocol::messages::{ListOffsetsResponse, TopicName};
        let partition = ListOffsetsPartitionResponse::default().with_partition_index(0).with_error_code(code).with_offset(0);
        let topic = ListOffsetsTopicResponse::default().with_name(TopicName(name("t"))).with_partitions(vec![partition]);
        reply(&ListOffsetsResponse::default().with_topics(vec![topic]), version)
    }

    /// A broker whose topic `t` answers a produce with `code`. No broker leads it in the first `leaderless` metadata replies, and
    /// the leader is not ready for its first requests for offsets: it answers them with the codes of `unready`.
    fn producing(code: i16, leaderless: usize, unready: &'static [i16]) -> crate::fake::Fake {
        use crate::fake::{api_versions, metadata, name, reply, serve, Answer};
        use kafka_protocol::messages::metadata_response::{MetadataResponsePartition, MetadataResponseTopic};
        use kafka_protocol::messages::produce_response::{PartitionProduceResponse, TopicProduceResponse};
        use kafka_protocol::messages::{ApiKey, BrokerId, MetadataResponse, ProduceResponse, TopicName};
        let (asked, offsets) = (std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0));
        serve(move |seen, port| match seen.api {
            ApiKey::ApiVersions => Answer::Reply(api_versions(seen.version)),
            ApiKey::ListOffsets => end_offset(unready.get(offsets.fetch_add(1, std::sync::atomic::Ordering::Relaxed)).copied().unwrap_or(0), seen.version),
            ApiKey::Metadata if asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < leaderless => {
                let partition = MetadataResponsePartition::default().with_partition_index(0).with_leader_id(BrokerId(-1));
                let topic = MetadataResponseTopic::default().with_name(Some(TopicName(name("t")))).with_partitions(vec![partition]);
                reply(&MetadataResponse::default().with_topics(vec![topic]), seen.version)
            }
            ApiKey::Metadata => Answer::Reply(metadata(port, seen.version)),
            _ => {
                let partition = PartitionProduceResponse::default().with_index(0).with_error_code(code).with_log_append_time_ms(-1);
                let topic = TopicProduceResponse::default().with_name(TopicName(name("t"))).with_partition_responses(vec![partition]);
                reply(&ProduceResponse::default().with_responses(vec![topic]), seen.version)
            }
        })
    }

    #[test]
    fn a_produce_is_sent_once_whatever_it_answers() {
        use kafka_protocol::messages::ApiKey;
        // NOT_LEADER_OR_FOLLOWER can follow the append; LEADER_NOT_AVAILABLE (5) is what a moving cluster says to a read.
        for code in [6, 56, 5] {
            let fake = producing(code, 0, &[]);
            let error = command(&fake, "PRODUCE t VALUE 'v'").err().unwrap();
            assert_eq!(fake.count(ApiKey::Produce), 1, "{code}: {}", error.message);
            assert_eq!(error.message.contains("may have been applied"), code != 5, "{code}: {}", error.message);
        }
        // What is asked before the record goes out is asked again while the cluster moves.
        let fake = producing(0, 2, &[]);
        command(&fake, "PRODUCE t VALUE 'v'").unwrap();
        assert_eq!((fake.count(ApiKey::Metadata), fake.count(ApiKey::Produce)), (3, 1));
        // A leader that is not ready says so before the record is sent: NOT_LEADER_OR_FOLLOWER, OFFSET_NOT_AVAILABLE.
        let fake = producing(0, 0, &[6, 78, 78]);
        command(&fake, "PRODUCE t VALUE 'v'").unwrap();
        assert_eq!((fake.count(ApiKey::ListOffsets), fake.count(ApiKey::Produce)), (4, 1));
    }

    /// A broker that coordinates every group, answering the changes with `codes` one after the other (the last one repeats). The
    /// lookups after the first `lookups` fail.
    fn coordinating(codes: &'static [i16], lookups: usize) -> crate::fake::Fake {
        use crate::fake::{api_versions, metadata, name, reply, serve, Answer};
        use kafka_protocol::messages::delete_groups_response::DeletableGroupResult;
        use kafka_protocol::messages::{ApiKey, BrokerId, DeleteGroupsResponse, FindCoordinatorResponse, GroupId};
        let (sent, found) = (std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0));
        serve(move |seen, port| match seen.api {
            ApiKey::ApiVersions => Answer::Reply(api_versions(seen.version)),
            ApiKey::Metadata => Answer::Reply(metadata(port, seen.version)),
            ApiKey::FindCoordinator => {
                // GROUP_AUTHORIZATION_FAILED once the lookups are used up.
                let code = if found.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < lookups { 0 } else { 30 };
                let response = FindCoordinatorResponse::default().with_error_code(code).with_node_id(BrokerId(1));
                reply(&response.with_host(name("127.0.0.1")).with_port(i32::from(port)), seen.version)
            }
            _ => {
                let code = codes[sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed).min(codes.len() - 1)];
                let result = DeletableGroupResult::default().with_group_id(GroupId(name("g"))).with_error_code(code);
                reply(&DeleteGroupsResponse::default().with_results(vec![result]), seen.version)
            }
        })
    }

    #[test]
    fn a_group_deletion_is_sent_again_only_when_the_coordinator_did_not_take_it() {
        use kafka_protocol::messages::ApiKey;
        // COORDINATOR_NOT_AVAILABLE: the deletion may be written, so asking again could answer that there is no such group.
        let fake = coordinating(&[15], 9);
        let error = command(&fake, "DELETE GROUP g").err().unwrap();
        assert!(error.message.contains("may have been applied"), "{}", error.message);
        assert_eq!(fake.count(ApiKey::DeleteGroups), 1);
        // NOT_COORDINATOR, then taken by the one looked up again.
        let fake = coordinating(&[16, 0], 9);
        command(&fake, "DELETE GROUP g").unwrap();
        assert_eq!((fake.count(ApiKey::FindCoordinator), fake.count(ApiKey::DeleteGroups)), (2, 2));
        // Unless the one before wrote it first: GROUP_ID_NOT_FOUND after that is not "there was no group".
        let fake = coordinating(&[16, 69], 9);
        assert!(command(&fake, "DELETE GROUP g").err().unwrap().message.contains("may have been applied"));
        let fake = coordinating(&[69], 9);
        let error = command(&fake, "DELETE GROUP g").err().unwrap();
        assert!(!error.message.contains("may have been applied"), "{}", error.message);
        // So is a lookup that fails after it, a coordinator that never takes it, and a cancel; a loading one wrote nothing.
        for (codes, lookups, unknown) in [(&[16][..], 1, true), (&[16], 99, true), (&[14], 1, false), (&[16, 7], 99, true)] {
            let fake = coordinating(codes, lookups);
            let error = command(&fake, "DELETE GROUP g").err().unwrap();
            // Said once, however many reasons there are to say it.
            assert_eq!(error.message.matches("may have been applied").count(), usize::from(unknown), "{codes:?} {lookups}: {}", error.message);
        }
        let fake = coordinating(&[16], 99);
        let config = crate::config::Config::parse(&format!("kafka://127.0.0.1:{}", fake.port)).unwrap();
        let mut cluster = Cluster::new(std::sync::Arc::new(config), None);
        let cancel = || fake.count(ApiKey::DeleteGroups) > 0 && fake.count(ApiKey::FindCoordinator) > 0;
        let control = Control { cancelled: &cancel, timeout: std::time::Duration::from_secs(5) };
        let error = cluster.delete_group("g", &control).unwrap_err();
        assert_eq!(error.code.as_deref(), Some(crate::wire::CHANGE_UNCONFIRMED), "{}", error.message);
    }

    #[test]
    fn a_change_that_went_through_is_not_undone_by_a_cancel_while_the_cluster_settles() {
        use crate::fake::{api_versions, metadata, name, reply, serve, Answer};
        use kafka_protocol::messages::create_topics_response::CreatableTopicResult;
        use kafka_protocol::messages::{ApiKey, CreateTopicsResponse, TopicName};
        use std::sync::atomic::{AtomicBool, Ordering};
        let made = std::sync::Arc::new(AtomicBool::new(false));
        let answered = std::sync::Arc::clone(&made);
        // The metadata never lists the new topic, so the command waits for it until the cancel.
        let fake = serve(move |seen, port| match seen.api {
            ApiKey::ApiVersions => Answer::Reply(api_versions(seen.version)),
            ApiKey::Metadata => Answer::Reply(metadata(port, seen.version)),
            _ => {
                answered.store(true, Ordering::Relaxed);
                reply(&CreateTopicsResponse::default().with_topics(vec![CreatableTopicResult::default().with_name(TopicName(name("new")))]), seen.version)
            }
        });
        let config = crate::config::Config::parse(&format!("kafka://127.0.0.1:{}", fake.port)).unwrap();
        let mut cluster = Cluster::new(std::sync::Arc::new(config), None);
        // Cancelled once the broker has said the topic is made.
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let cancel = || made.load(Ordering::Relaxed) && asked.fetch_add(1, Ordering::Relaxed) > 4;
        let control = Control { cancelled: &cancel, timeout: std::time::Duration::from_secs(5) };
        let options = Options { offset: 0, limit: 10, show_internal: false };
        let started = std::time::Instant::now();
        run(&mut cluster, engine_driver_kit::kafka::parse("CREATE TOPIC new").unwrap(), &options, &control).unwrap();
        assert!(started.elapsed() < SETTLE, "{:?}", started.elapsed());
    }

    /// A broker that stamps a record on append says when: that is the time shown.
    #[test]
    fn a_produce_shows_the_time_the_broker_stamped() {
        use crate::fake::{api_versions, metadata, name, reply, serve, Answer};
        use kafka_protocol::messages::produce_response::{PartitionProduceResponse, TopicProduceResponse};
        use kafka_protocol::messages::{ApiKey, ProduceResponse, TopicName};
        let fake = serve(|seen, port| match seen.api {
            ApiKey::ApiVersions => Answer::Reply(api_versions(seen.version)),
            ApiKey::Metadata => Answer::Reply(metadata(port, seen.version)),
            ApiKey::ListOffsets => end_offset(0, seen.version),
            _ => {
                let partition = PartitionProduceResponse::default().with_index(0).with_base_offset(7).with_log_append_time_ms(1234);
                let topic = TopicProduceResponse::default().with_name(TopicName(name("t"))).with_partition_responses(vec![partition]);
                reply(&ProduceResponse::default().with_responses(vec![topic]), seen.version)
            }
        });
        let outcome = command(&fake, "PRODUCE t VALUE 'v'").unwrap();
        assert_eq!(outcome.table.rows[0][2..4], [Cell::Int(7), Cell::Int(1234)]);
    }

    #[test]
    fn lag_of_a_group_that_does_not_exist_says_so() {
        use crate::fake::{api_versions, metadata, name, reply, serve, Answer};
        use kafka_protocol::messages::consumer_group_describe_response::DescribedGroup as NewGroup;
        use kafka_protocol::messages::describe_groups_response::DescribedGroup;
        use kafka_protocol::messages::{ApiKey, BrokerId, ConsumerGroupDescribeResponse, DescribeGroupsResponse, FindCoordinatorResponse, OffsetFetchResponse};
        let fake = serve(|seen, port| match seen.api {
            ApiKey::ApiVersions => Answer::Reply(api_versions(seen.version)),
            ApiKey::Metadata => Answer::Reply(metadata(port, seen.version)),
            ApiKey::FindCoordinator => {
                reply(&FindCoordinatorResponse::default().with_node_id(BrokerId(1)).with_host(name("127.0.0.1")).with_port(i32::from(port)), seen.version)
            }
            ApiKey::ConsumerGroupDescribe => reply(&ConsumerGroupDescribeResponse::default().with_groups(vec![NewGroup::default().with_error_code(69)]), seen.version),
            ApiKey::DescribeGroups => reply(&DescribeGroupsResponse::default().with_groups(vec![DescribedGroup::default().with_group_state(name("Dead"))]), seen.version),
            _ => reply(&OffsetFetchResponse::default(), seen.version),
        });
        let error = command(&fake, "LAG nobody").err().unwrap();
        assert_eq!(error.code.as_deref(), Some("kafka.group_id_not_found"), "{}", error.message);
        assert!(error.message.contains("`nobody`"), "{}", error.message);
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
