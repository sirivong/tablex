//! The text language of a Kafka connection (the one `dbengine-kafka` runs), shared by the driver,
//! the agent tools and the app: one command per request, keywords in any case, names bare or
//! between `"…"`, text between `'…'` (`''` for a quote inside), `--` and `/* */` comments, an
//! optional closing `;`.
//!
//! ```text
//! SHOW TOPICS | GROUPS | BROKERS | CLUSTER
//! SHOW CONFIGS TOPIC <name> | BROKER <id>
//! DESCRIBE TOPIC <name> | GROUP <id>
//! LAG <group>
//! CONSUME <topic> [PARTITION <n>] [FROM NEWEST | OLDEST | OFFSET <n> | TIMESTAMP <ms | 'ISO'>] [FILTER '<text>']
//! PRODUCE <topic> [PARTITION <n>] [KEY [BASE64] '<text>'] [VALUE [BASE64] '<text>'] [HEADER '<name>' = '<text>']...
//! CREATE TOPIC <name> [PARTITIONS <n>] [REPLICATION <n>] [CONFIG '<name>' = '<value>' [, ...]]
//! ALTER TOPIC <name> ADD PARTITIONS TO <n> | SET CONFIG '<name>' = '<value>' [, ...] | RESET CONFIG '<name>' [, ...]
//! RESET GROUP <id> TOPIC <name> [PARTITION <n>] TO EARLIEST | LATEST | OFFSET <n> | TIMESTAMP <ms | 'ISO'>
//! DELETE TOPIC <name>
//! DELETE GROUP <id>
//! ```
//!
//! A command that reads is [`Class::Read`], one that changes something plain [`Class::Write`], and
//! the ones that cannot be taken back (a topic or group deleted, offsets moved) [`Class::Dangerous`].

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Start {
    Newest,
    Oldest,
    Offset(i64),
    /// Milliseconds since the epoch.
    Timestamp(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Consume {
    pub topic: String,
    pub partition: Option<i32>,
    pub start: Start,
    pub filter: Option<String>,
}

/// The bytes of a key or a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Payload {
    Text(String),
    Binary(Vec<u8>),
}

impl Payload {
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Text(text) => text.into_bytes(),
            Self::Binary(bytes) => bytes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Produce {
    pub topic: String,
    pub partition: Option<i32>,
    pub key: Option<Payload>,
    /// `None`: a record with no value (a tombstone).
    pub value: Option<Payload>,
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResetTo {
    Earliest,
    Latest,
    Offset(i64),
    Timestamp(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resource {
    Topic(String),
    Broker(i32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    ShowTopics,
    ShowGroups,
    ShowBrokers,
    ShowCluster,
    ShowConfigs(Resource),
    DescribeTopic(String),
    DescribeGroup(String),
    Lag(String),
    Consume(Consume),
    Produce(Produce),
    CreateTopic { name: String, partitions: Option<i32>, replication: Option<i16>, configs: Vec<(String, String)> },
    AddPartitions { name: String, total: i32 },
    /// `(name, Some(value))` sets, `(name, None)` goes back to the default.
    AlterConfigs { name: String, changes: Vec<(String, Option<String>)> },
    DeleteTopic(String),
    DeleteGroup(String),
    ResetOffsets { group: String, topic: String, partition: Option<i32>, to: ResetTo },
}

/// What a command does to the cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Read,
    Write,
    /// Cannot be taken back: why.
    Dangerous(&'static str),
}

impl Command {
    pub fn class(&self) -> Class {
        match self {
            Self::ShowTopics
            | Self::ShowGroups
            | Self::ShowBrokers
            | Self::ShowCluster
            | Self::ShowConfigs(_)
            | Self::DescribeTopic(_)
            | Self::DescribeGroup(_)
            | Self::Lag(_)
            | Self::Consume(_) => Class::Read,
            Self::Produce(_) | Self::CreateTopic { .. } => Class::Write,
            Self::AddPartitions { .. } => Class::Dangerous("ALTER TOPIC ADD PARTITIONS cannot be undone (a topic never loses partitions) and changes which partition a key goes to"),
            Self::AlterConfigs { .. } => Class::Dangerous("ALTER TOPIC SET or RESET CONFIG changes how the brokers keep or delete the messages of the topic (retention, compaction), which can remove data"),
            Self::DeleteTopic(_) => Class::Dangerous("DELETE TOPIC removes the topic and every message in it"),
            Self::DeleteGroup(_) => Class::Dangerous("DELETE GROUP removes the group and its committed offsets"),
            Self::ResetOffsets { .. } => Class::Dangerous("RESET GROUP moves the committed offsets of the group: its consumers read again or skip messages"),
        }
    }

    /// The first words of the command, for a notice (`DELETE TOPIC`).
    pub fn verb(&self) -> &'static str {
        match self {
            Self::ShowTopics => "SHOW TOPICS",
            Self::ShowGroups => "SHOW GROUPS",
            Self::ShowBrokers => "SHOW BROKERS",
            Self::ShowCluster => "SHOW CLUSTER",
            Self::ShowConfigs(_) => "SHOW CONFIGS",
            Self::DescribeTopic(_) => "DESCRIBE TOPIC",
            Self::DescribeGroup(_) => "DESCRIBE GROUP",
            Self::Lag(_) => "LAG",
            Self::Consume(_) => "CONSUME",
            Self::Produce(_) => "PRODUCE",
            Self::CreateTopic { .. } => "CREATE TOPIC",
            Self::AddPartitions { .. } | Self::AlterConfigs { .. } => "ALTER TOPIC",
            Self::DeleteTopic(_) => "DELETE TOPIC",
            Self::DeleteGroup(_) => "DELETE GROUP",
            Self::ResetOffsets { .. } => "RESET GROUP",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// A bare word (a keyword, a name, a number).
    Word(String),
    /// A `"…"` name.
    Name(String),
    /// A `'…'` text.
    Text(String),
    Comma,
    Equals,
}

fn tokenize(text: &str) -> Result<Vec<Token>, String> {
    let mut tokens = Vec::new();
    let mut ended = None;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            c if c.is_whitespace() => {}
            // Only a closing one: what follows may be a comment.
            ';' => ended = ended.or(Some(tokens.len())),
            ',' => tokens.push(Token::Comma),
            '=' => tokens.push(Token::Equals),
            '-' if chars.peek() == Some(&'-') => {
                for rest in chars.by_ref() {
                    if rest == '\n' {
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                let mut closed = false;
                for rest in chars.by_ref() {
                    if last == '*' && rest == '/' {
                        closed = true;
                        break;
                    }
                    last = rest;
                }
                if !closed {
                    return Err("a /* comment is not closed".into());
                }
            }
            quote @ ('\'' | '"') => {
                let mut value = String::new();
                loop {
                    match chars.next() {
                        None => return Err(format!("a {quote} is not closed")),
                        Some(c) if c == quote => {
                            if chars.peek() == Some(&quote) {
                                chars.next();
                                value.push(quote);
                            } else {
                                break;
                            }
                        }
                        Some(c) => value.push(c),
                    }
                }
                tokens.push(if quote == '\'' { Token::Text(value) } else { Token::Name(value) });
            }
            c if c.is_alphanumeric() || matches!(c, '_' | '.' | '-' | '+' | ':') => {
                let mut word = String::from(c);
                while let Some(next) = chars.peek() {
                    if next.is_alphanumeric() || matches!(next, '_' | '.' | '-' | '+' | ':') {
                        word.push(*next);
                        chars.next();
                    } else {
                        break;
                    }
                }
                tokens.push(Token::Word(word));
            }
            other => return Err(format!("unexpected `{other}`")),
        }
    }
    if ended.is_some_and(|ended| tokens.len() > ended) {
        return Err("one command per request: remove what follows the `;`".into());
    }
    Ok(tokens)
}

struct Parser {
    tokens: std::vec::IntoIter<Token>,
    peeked: Option<Token>,
}

impl Parser {
    fn peek(&mut self) -> Option<&Token> {
        if self.peeked.is_none() {
            self.peeked = self.tokens.next();
        }
        self.peeked.as_ref()
    }

    fn next(&mut self) -> Option<Token> {
        self.peeked.take().or_else(|| self.tokens.next())
    }

    /// The next token if it is the keyword `word`.
    fn keyword(&mut self, word: &str) -> bool {
        if matches!(self.peek(), Some(Token::Word(found)) if found.eq_ignore_ascii_case(word)) {
            self.next();
            true
        } else {
            false
        }
    }

    fn expect_keyword(&mut self, word: &str) -> Result<(), String> {
        if self.keyword(word) {
            Ok(())
        } else {
            Err(format!("expected {word}"))
        }
    }

    /// A topic, group or config name: bare word, `"name"` or `'name'`.
    fn name(&mut self, what: &str) -> Result<String, String> {
        match self.next() {
            Some(Token::Word(name) | Token::Name(name) | Token::Text(name)) if !name.is_empty() => Ok(name),
            _ => Err(format!("expected {what}")),
        }
    }

    fn text(&mut self, what: &str) -> Result<String, String> {
        match self.next() {
            Some(Token::Text(text)) => Ok(text),
            _ => Err(format!("expected {what} between quotes: '…'")),
        }
    }

    fn integer(&mut self, what: &str) -> Result<i64, String> {
        match self.next() {
            Some(Token::Word(word)) => word.parse().map_err(|_| format!("`{word}` is not a number ({what})")),
            _ => Err(format!("expected {what}, a number")),
        }
    }

    fn small(&mut self, what: &str) -> Result<i32, String> {
        let number = self.integer(what)?;
        i32::try_from(number).map_err(|_| format!("{what} {number} is too large"))
    }

    fn payload(&mut self, what: &str) -> Result<Payload, String> {
        if self.keyword("BASE64") {
            let text = self.text(&format!("the base64 of the {what}"))?;
            return B64
                .decode(text.trim())
                .map(Payload::Binary)
                .map_err(|_| format!("the {what} is not base64"));
        }
        Ok(Payload::Text(self.text(&format!("the {what}"))?))
    }

    /// A time: milliseconds since the epoch, or `'2026-12-01 10:30:00'` (UTC).
    fn time(&mut self) -> Result<i64, String> {
        match self.next() {
            Some(Token::Word(word)) => word
                .parse::<i64>()
                .ok()
                .filter(|millis| *millis >= 0)
                .ok_or_else(|| format!("`{word}` is not a time in milliseconds since 1970")),
            Some(Token::Text(text)) => parse_time(&text).ok_or_else(|| format!("`{text}` is not a time: use 2026-12-01 10:30:00 (UTC) or milliseconds")),
            _ => Err("expected a time: milliseconds or '2026-12-01 10:30:00'".into()),
        }
    }

    fn finished(&mut self) -> Result<(), String> {
        match self.next() {
            None => Ok(()),
            Some(Token::Word(word) | Token::Name(word) | Token::Text(word)) => Err(format!("unexpected `{word}`")),
            Some(_) => Err("unexpected `,` or `=`".into()),
        }
    }

    fn config_pairs(&mut self) -> Result<Vec<(String, String)>, String> {
        let mut pairs = Vec::new();
        loop {
            let name = self.text("a config name")?;
            if !matches!(self.next(), Some(Token::Equals)) {
                return Err("expected `=` after a config name".into());
            }
            pairs.push((name, self.text("a config value")?));
            if matches!(self.peek(), Some(Token::Comma)) {
                self.next();
            } else {
                return Ok(pairs);
            }
        }
    }
}

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// `2026-12-01`, `2026-12-01 10:30`, `2026-12-01T10:30:00.250Z`: UTC milliseconds.
pub fn parse_time(text: &str) -> Option<i64> {
    let text = text.trim().trim_end_matches(['Z', 'z']);
    let (date, time) = match text.split_once(['T', ' ']) {
        Some((date, time)) => (date, time.trim()),
        None => (text, ""),
    };
    let mut parts = date.split('-');
    let (year, month, day) = (parts.next()?.parse::<i64>().ok()?, parts.next()?.parse::<i64>().ok()?, parts.next()?.parse::<i64>().ok()?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=days_in_month).contains(&day) || !(1970..=9999).contains(&year) {
        return None;
    }
    let (clock, fraction) = time.split_once('.').unwrap_or((time, ""));
    let mut fields = clock.split(':');
    // Unsigned: `-1:30` is no time of day.
    let number = |field: &str| field.parse::<u32>().ok().map(i64::from);
    let hour = fields.next().filter(|field| !field.is_empty()).map_or(Some(0), number)?;
    let minute = fields.next().map_or(Some(0), number)?;
    let second = fields.next().map_or(Some(0), number)?;
    if fields.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let millis = if fraction.is_empty() {
        0
    } else if fraction.len() <= 9 && fraction.bytes().all(|b| b.is_ascii_digit()) {
        let digits: String = fraction.chars().chain(std::iter::repeat('0')).take(3).collect();
        digits.parse::<i64>().ok()?
    } else {
        return None;
    };
    Some(((days_from_civil(year, month, day) * 24 + hour) * 60 + minute) * 60_000 + second * 1000 + millis)
}

/// The statement for a text that is one command.
pub fn parse(text: &str) -> Result<Command, String> {
    let tokens = tokenize(text)?;
    if tokens.is_empty() {
        return Err("the request has no command".into());
    }
    let mut p = Parser { tokens: tokens.into_iter(), peeked: None };
    let command = parse_command(&mut p)?;
    p.finished()?;
    Ok(command)
}

fn parse_command(p: &mut Parser) -> Result<Command, String> {
    let Some(Token::Word(verb)) = p.next() else {
        return Err("a command starts with SHOW, DESCRIBE, LAG, CONSUME, PRODUCE, CREATE, ALTER, RESET or DELETE".into());
    };
    match verb.to_ascii_uppercase().as_str() {
        "SHOW" => {
            if p.keyword("TOPICS") {
                Ok(Command::ShowTopics)
            } else if p.keyword("GROUPS") {
                Ok(Command::ShowGroups)
            } else if p.keyword("BROKERS") {
                Ok(Command::ShowBrokers)
            } else if p.keyword("CLUSTER") {
                Ok(Command::ShowCluster)
            } else if p.keyword("CONFIGS") {
                if p.keyword("TOPIC") {
                    Ok(Command::ShowConfigs(Resource::Topic(p.name("a topic name")?)))
                } else if p.keyword("BROKER") {
                    Ok(Command::ShowConfigs(Resource::Broker(p.small("a broker id")?)))
                } else {
                    Err("expected TOPIC or BROKER".into())
                }
            } else {
                Err("SHOW takes TOPICS, GROUPS, BROKERS, CLUSTER or CONFIGS".into())
            }
        }
        "DESCRIBE" => {
            if p.keyword("TOPIC") {
                Ok(Command::DescribeTopic(p.name("a topic name")?))
            } else if p.keyword("GROUP") {
                Ok(Command::DescribeGroup(p.name("a group id")?))
            } else {
                Err("DESCRIBE takes TOPIC or GROUP".into())
            }
        }
        "LAG" => Ok(Command::Lag(p.name("a group id")?)),
        "CONSUME" => {
            let mut consume = Consume { topic: p.name("a topic name")?, partition: None, start: Start::Newest, filter: None };
            let (mut partition, mut from, mut filter) = (false, false, false);
            loop {
                if p.keyword("PARTITION") {
                    if std::mem::replace(&mut partition, true) {
                        return Err("PARTITION twice".into());
                    }
                    let index = p.small("a partition")?;
                    if index < 0 {
                        return Err("a partition is 0 or more".into());
                    }
                    consume.partition = Some(index);
                } else if p.keyword("FROM") {
                    if std::mem::replace(&mut from, true) {
                        return Err("FROM twice".into());
                    }
                    consume.start = if p.keyword("NEWEST") {
                        Start::Newest
                    } else if p.keyword("OLDEST") {
                        Start::Oldest
                    } else if p.keyword("OFFSET") {
                        let offset = p.integer("an offset")?;
                        if offset < 0 {
                            return Err("an offset is 0 or more".into());
                        }
                        Start::Offset(offset)
                    } else if p.keyword("TIMESTAMP") {
                        Start::Timestamp(p.time()?)
                    } else {
                        return Err("FROM takes NEWEST, OLDEST, OFFSET <n> or TIMESTAMP <time>".into());
                    };
                } else if p.keyword("FILTER") {
                    if std::mem::replace(&mut filter, true) {
                        return Err("FILTER twice".into());
                    }
                    let text = p.text("the filter text")?;
                    consume.filter = (!text.is_empty()).then_some(text);
                } else {
                    return Ok(Command::Consume(consume));
                }
            }
        }
        "PRODUCE" => {
            let mut produce = Produce { topic: p.name("a topic name")?, partition: None, key: None, value: None, headers: Vec::new() };
            loop {
                if p.keyword("PARTITION") {
                    let index = p.small("a partition")?;
                    if index < 0 {
                        return Err("a partition is 0 or more".into());
                    }
                    if produce.partition.replace(index).is_some() {
                        return Err("PARTITION twice".into());
                    }
                } else if p.keyword("KEY") {
                    if produce.key.replace(p.payload("key")?).is_some() {
                        return Err("KEY twice".into());
                    }
                } else if p.keyword("VALUE") {
                    if produce.value.replace(p.payload("value")?).is_some() {
                        return Err("VALUE twice".into());
                    }
                } else if p.keyword("HEADER") {
                    let name = p.text("a header name")?;
                    if !matches!(p.next(), Some(Token::Equals)) {
                        return Err("expected `=` after a header name".into());
                    }
                    produce.headers.push((name, p.text("a header value")?));
                } else {
                    return Ok(Command::Produce(produce));
                }
            }
        }
        "CREATE" => {
            p.expect_keyword("TOPIC")?;
            let name = p.name("a topic name")?;
            let (mut partitions, mut replication, mut configs) = (None, None, Vec::new());
            loop {
                if p.keyword("PARTITIONS") {
                    let count = p.small("the number of partitions")?;
                    if count < 1 {
                        return Err("a topic has at least one partition".into());
                    }
                    partitions = Some(count);
                } else if p.keyword("REPLICATION") {
                    let count = p.small("the replication factor")?;
                    replication = Some(i16::try_from(count).ok().filter(|count| *count >= 1).ok_or("the replication factor is 1 or more")?);
                } else if p.keyword("CONFIG") {
                    configs.extend(p.config_pairs()?);
                } else {
                    return Ok(Command::CreateTopic { name, partitions, replication, configs });
                }
            }
        }
        "ALTER" => {
            p.expect_keyword("TOPIC")?;
            let name = p.name("a topic name")?;
            if p.keyword("ADD") {
                p.expect_keyword("PARTITIONS")?;
                p.expect_keyword("TO")?;
                let total = p.small("the new number of partitions")?;
                if total < 1 {
                    return Err("a topic has at least one partition".into());
                }
                Ok(Command::AddPartitions { name, total })
            } else if p.keyword("SET") {
                p.expect_keyword("CONFIG")?;
                let changes = p.config_pairs()?.into_iter().map(|(name, value)| (name, Some(value))).collect();
                Ok(Command::AlterConfigs { name, changes })
            } else if p.keyword("RESET") {
                p.expect_keyword("CONFIG")?;
                let mut changes = vec![(p.text("a config name")?, None)];
                while matches!(p.peek(), Some(Token::Comma)) {
                    p.next();
                    changes.push((p.text("a config name")?, None));
                }
                Ok(Command::AlterConfigs { name, changes })
            } else {
                Err("ALTER TOPIC takes ADD PARTITIONS TO <n>, SET CONFIG or RESET CONFIG".into())
            }
        }
        "DELETE" => {
            if p.keyword("TOPIC") {
                Ok(Command::DeleteTopic(p.name("a topic name")?))
            } else if p.keyword("GROUP") {
                Ok(Command::DeleteGroup(p.name("a group id")?))
            } else {
                Err("DELETE takes TOPIC or GROUP".into())
            }
        }
        "RESET" => {
            p.expect_keyword("GROUP")?;
            let group = p.name("a group id")?;
            p.expect_keyword("TOPIC")?;
            let topic = p.name("a topic name")?;
            let partition = if p.keyword("PARTITION") {
                let index = p.small("a partition")?;
                if index < 0 {
                    return Err("a partition is 0 or more".into());
                }
                Some(index)
            } else {
                None
            };
            p.expect_keyword("TO")?;
            let to = if p.keyword("EARLIEST") {
                ResetTo::Earliest
            } else if p.keyword("LATEST") {
                ResetTo::Latest
            } else if p.keyword("OFFSET") {
                let offset = p.integer("an offset")?;
                if offset < 0 {
                    return Err("an offset is 0 or more".into());
                }
                ResetTo::Offset(offset)
            } else if p.keyword("TIMESTAMP") {
                ResetTo::Timestamp(p.time()?)
            } else {
                return Err("TO takes EARLIEST, LATEST, OFFSET <n> or TIMESTAMP <time>".into());
            };
            Ok(Command::ResetOffsets { group, topic, partition, to })
        }
        other => Err(format!("`{other}` is not a command: SHOW, DESCRIBE, LAG, CONSUME, PRODUCE, CREATE, ALTER, RESET or DELETE")),
    }
}

/// A name as the language writes it: bare when it is made of letters, digits and `._-`, else `"…"`.
pub fn quote_name(name: &str) -> String {
    let bare = !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        && !name.starts_with('-')
        && !matches!(name.to_ascii_uppercase().as_str(), "PARTITION" | "FROM" | "FILTER" | "KEY" | "VALUE" | "HEADER" | "TO" | "TOPIC");
    if bare {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// A text as the language writes it: `'…'`.
pub fn quote_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The command a topic tab runs: `CONSUME topic [PARTITION n] [FROM …] [FILTER '…']`.
pub fn consume_statement(topic: &str, partition: Option<i32>, start: &Start, filter: &str) -> String {
    let mut text = format!("CONSUME {}", quote_name(topic));
    if let Some(partition) = partition {
        text.push_str(&format!(" PARTITION {partition}"));
    }
    match start {
        Start::Newest => {}
        Start::Oldest => text.push_str(" FROM OLDEST"),
        Start::Offset(offset) => text.push_str(&format!(" FROM OFFSET {offset}")),
        Start::Timestamp(millis) => text.push_str(&format!(" FROM TIMESTAMP {millis}")),
    }
    if !filter.trim().is_empty() {
        text.push_str(&format!(" FILTER {}", quote_text(filter.trim())));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(text: &str) -> Command {
        parse(text).unwrap_or_else(|error| panic!("{text}: {error}"))
    }

    #[test]
    fn consume_takes_its_clauses_in_any_order() {
        assert_eq!(
            ok("consume orders;"),
            Command::Consume(Consume { topic: "orders".into(), partition: None, start: Start::Newest, filter: None })
        );
        assert_eq!(
            ok("CONSUME \"my topic\" FILTER 'it''s' FROM OFFSET 42 PARTITION 3 -- note"),
            Command::Consume(Consume { topic: "my topic".into(), partition: Some(3), start: Start::Offset(42), filter: Some("it's".into()) })
        );
        assert_eq!(
            ok("CONSUME t FROM TIMESTAMP '2026-12-01 10:30:15.5'"),
            Command::Consume(Consume { topic: "t".into(), partition: None, start: Start::Timestamp(1_796_121_015_500), filter: None })
        );
        assert!(matches!(ok("CONSUME t FROM oldest"), Command::Consume(Consume { start: Start::Oldest, .. })));
        assert!(parse("CONSUME t FROM OFFSET -1").is_err());
        assert!(parse("CONSUME t PARTITION 1 PARTITION 2").is_err());
        assert!(parse("CONSUME t FROM LATER").is_err());
        assert!(parse("CONSUME t extra").is_err());
        assert!(parse("CONSUME").is_err());
    }

    #[test]
    fn times_are_utc() {
        assert_eq!(parse_time("1970-01-01"), Some(0));
        assert_eq!(parse_time("1970-01-02T00:00:01.250Z"), Some(86_401_250));
        assert_eq!(parse_time("2024-02-29 12:00"), Some(1_709_208_000_000));
        assert_eq!(parse_time("2026-13-01"), None);
        assert_eq!(parse_time("yesterday"), None);
        assert_eq!(parse_time("2026-12-01 25:00"), None);
        for negative in ["2026-12-01 -1:00", "2026-12-01 10:-30", "2026-12-01 10:30:-1"] {
            assert_eq!(parse_time(negative), None, "{negative}");
        }
        // A day the month does not have, and a leap day only in a leap year.
        assert_eq!(parse_time("2026-02-31"), None);
        assert_eq!(parse_time("2026-04-31"), None);
        assert_eq!(parse_time("2025-02-29"), None);
        assert_eq!(parse_time("2100-02-29"), None);
        assert_eq!(parse_time("2000-02-29"), Some(951_782_400_000));
        // Milliseconds before 1970 are no time to read from.
        assert!(parse("CONSUME t FROM TIMESTAMP -5").is_err());
        assert!(parse("RESET GROUP g TOPIC t TO TIMESTAMP -1").is_err());
        assert!(parse("CONSUME t FROM TIMESTAMP '2026-02-31'").is_err());
    }

    #[test]
    fn produce_takes_each_clause_once_but_any_number_of_headers() {
        for twice in ["PRODUCE t KEY 'a' KEY 'b'", "PRODUCE t VALUE 'a' value 'b'", "PRODUCE t PARTITION 0 PARTITION 1"] {
            assert!(parse(twice).is_err_and(|reason| reason.ends_with("twice")), "{twice}");
        }
        let Command::Produce(produce) = ok("PRODUCE t HEADER 'h' = '1' HEADER 'h' = '2'") else { panic!("a produce") };
        assert_eq!(produce.headers, [("h".to_owned(), "1".to_owned()), ("h".to_owned(), "2".to_owned())]);
    }

    #[test]
    fn produce_reads_key_value_headers_and_binary() {
        let Command::Produce(produce) = ok("PRODUCE orders PARTITION 1 KEY 'k1' VALUE '{\"a\":1}' HEADER 'trace' = 'abc' HEADER 'x'='y'") else { panic!() };
        assert_eq!(produce.partition, Some(1));
        assert_eq!(produce.key, Some(Payload::Text("k1".into())));
        assert_eq!(produce.value, Some(Payload::Text("{\"a\":1}".into())));
        assert_eq!(produce.headers, [("trace".into(), "abc".into()), ("x".into(), "y".into())]);
        let Command::Produce(binary) = ok("produce t value base64 'AP8='") else { panic!() };
        assert_eq!(binary.value, Some(Payload::Binary(vec![0, 255])));
        assert_eq!(binary.key, None);
        assert!(parse("produce t value base64 '!!'").is_err());
        assert!(parse("produce t value 42").is_err());
    }

    #[test]
    fn admin_commands_and_their_class() {
        assert_eq!(
            ok("CREATE TOPIC t PARTITIONS 3 REPLICATION 2 CONFIG 'retention.ms'='1000', 'cleanup.policy' = 'compact'"),
            Command::CreateTopic {
                name: "t".into(),
                partitions: Some(3),
                replication: Some(2),
                configs: vec![("retention.ms".into(), "1000".into()), ("cleanup.policy".into(), "compact".into())]
            }
        );
        assert_eq!(ok("ALTER TOPIC t ADD PARTITIONS TO 6"), Command::AddPartitions { name: "t".into(), total: 6 });
        assert_eq!(
            ok("ALTER TOPIC t RESET CONFIG 'a', 'b'"),
            Command::AlterConfigs { name: "t".into(), changes: vec![("a".into(), None), ("b".into(), None)] }
        );
        assert_eq!(
            ok("RESET GROUP g TOPIC t PARTITION 0 TO TIMESTAMP 1000"),
            Command::ResetOffsets { group: "g".into(), topic: "t".into(), partition: Some(0), to: ResetTo::Timestamp(1000) }
        );
        let class = |text: &str| ok(text).class();
        for read in ["SHOW TOPICS", "show groups", "SHOW BROKERS", "SHOW CLUSTER", "SHOW CONFIGS TOPIC t", "SHOW CONFIGS BROKER 1", "DESCRIBE TOPIC t", "DESCRIBE GROUP g", "LAG g", "CONSUME t"] {
            assert_eq!(class(read), Class::Read, "{read}");
        }
        for write in ["PRODUCE t VALUE 'v'", "CREATE TOPIC t"] {
            assert_eq!(class(write), Class::Write, "{write}");
        }
        for danger in [
            "DELETE TOPIC t",
            "DELETE GROUP g",
            "RESET GROUP g TOPIC t TO EARLIEST",
            "ALTER TOPIC t ADD PARTITIONS TO 2",
            "ALTER TOPIC t SET CONFIG 'a'='b'",
            "ALTER TOPIC t RESET CONFIG 'a'",
        ] {
            assert!(matches!(class(danger), Class::Dangerous(_)), "{danger}");
        }
        assert!(parse("DROP TOPIC t").is_err());
        assert!(parse("SHOW TABLES").is_err());
        assert!(parse("SHOW TOPICS; DELETE TOPIC t").is_err());
        assert!(parse("  ").is_err());
        assert!(parse("SHOW 'x").is_err());
        assert!(parse("SHOW TOPICS /* open").is_err());
        assert_eq!(ok("SHOW TOPICS ; -- done").verb(), "SHOW TOPICS");
    }

    #[test]
    fn statements_the_app_writes_parse_back() {
        for (topic, partition, start, filter) in [
            ("orders", None, Start::Newest, ""),
            ("a b\"c", Some(2), Start::Oldest, "it's"),
            ("partition", None, Start::Offset(7), "x"),
            ("t.1-x_y", Some(0), Start::Timestamp(1_700_000_000_000), " padded "),
        ] {
            let text = consume_statement(topic, partition, &start, filter);
            let Command::Consume(consume) = ok(&text) else { panic!("{text}") };
            assert_eq!((consume.topic.as_str(), consume.partition, &consume.start), (topic, partition, &start), "{text}");
            assert_eq!(consume.filter.as_deref(), Some(filter.trim()).filter(|f| !f.is_empty()), "{text}");
        }
        assert_eq!(quote_name("orders"), "orders");
        assert_eq!(quote_name("to"), "\"to\"");
        assert_eq!(quote_name("a b"), "\"a b\"");
        assert_eq!(quote_text("it's"), "'it''s'");
    }
}
