//! Column types of the databases, read into a few kinds, and what each language writes for a kind.
//!
//! The type text is what the driver reports (`character varying(255)`, `bigint unsigned`, `Nullable(String)`, `NUMBER(10,0)`,
//! `INTEGER[]`): [`classify`] looks at the base name, the size arguments and the wrappers, with the server's own habits where the
//! same name means different things (`float`, SQLite's 64-bit `INTEGER`, MySQL's `tinyint(1)`, Oracle's `NUMBER`).

use super::Language;
use crate::ports::ConnectionKind;

/// What a column holds, whatever the database calls it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Kind {
    /// `bits` is 8, 16, 32 or 64.
    Int { bits: u8, unsigned: bool },
    Float32,
    Float64,
    /// Exact decimals, money, and integers wider than 64 bits.
    Decimal,
    Bool,
    Text,
    Bytes,
    Date,
    Time,
    DateTime,
    DateTimeTz,
    Uuid,
    Json,
    Array(Box<Kind>),
    /// A type this does not know: the language's "anything".
    Other,
}

/// `Nullable(x)` and `LowCardinality(x)` (ClickHouse) peeled off `raw`; whether a `Nullable` was among them.
fn unwrap_clickhouse(raw: &str) -> (&str, bool) {
    let mut text = raw.trim();
    let mut nullable = false;
    loop {
        let lower = text.to_ascii_lowercase();
        let inner = ["nullable(", "lowcardinality("].iter().find(|prefix| lower.starts_with(**prefix) && text.ends_with(')')).map(|prefix| (prefix.len(), *prefix == "nullable("));
        match inner {
            Some((skip, is_nullable)) => {
                text = text[skip..text.len() - 1].trim();
                nullable |= is_nullable;
            }
            None => return (text, nullable),
        }
    }
}

/// Whether the type text says the column may be NULL by itself (a ClickHouse `Nullable(...)`).
pub(super) fn wrapped_nullable(raw: &str) -> bool {
    unwrap_clickhouse(raw).1
}

/// The kind of the column type `raw` on a server of `kind`.
pub(super) fn classify(raw: &str, server: ConnectionKind) -> Kind {
    let (text, _) = unwrap_clickhouse(raw);
    // Trino labels a time zone aware timestamp `(utc)` (shown as an instant) and a type text cannot write back `(read-only)`.
    let text = if matches!(server, ConnectionKind::Trino | ConnectionKind::Cassandra | ConnectionKind::Elasticsearch) {
        text.trim_end().trim_end_matches(" (utc)").trim_end_matches(" (read-only)")
    } else {
        text
    };
    let lower = text.to_ascii_lowercase();
    if server == ConnectionKind::Cassandra {
        return classify_cql(text, &lower);
    }
    if server == ConnectionKind::Elasticsearch {
        return classify_search(&lower);
    }
    if server == ConnectionKind::Dynamodb {
        return classify_dynamodb(&lower);
    }
    // ClickHouse `Array(x)`, PostgreSQL / DuckDB `x[]` (also `x[3]`), PostgreSQL's catalog name `_int4`.
    if let Some(inner) = lower.strip_prefix("array(").and_then(|rest| rest.strip_suffix(')')) {
        return Kind::Array(Box::new(classify(&text[6..6 + inner.len()], server)));
    }
    if let Some(open) = lower.rfind('[').filter(|_| lower.ends_with(']')) {
        return Kind::Array(Box::new(classify(&text[..open], server)));
    }
    if lower.starts_with('_') && server == ConnectionKind::PostgreSql && lower.len() > 1 {
        return Kind::Array(Box::new(classify(&text[1..], server)));
    }
    // The size arguments: `numeric(10,2)` is `numeric` with `10,2`.
    let (base, args) = match lower.find('(') {
        Some(open) => {
            let close = lower.rfind(')').unwrap_or(lower.len());
            let after = lower.get(close + 1..).unwrap_or("");
            (format!("{}{}", lower[..open].trim_end(), after), lower[open + 1..close.max(open + 1)].trim().to_owned())
        }
        None => (lower.clone(), String::new()),
    };
    let unsigned = base.contains("unsigned");
    let base = base.replace("unsigned", "").replace("zerofill", "").replace("signed", "");
    let base = base.split_whitespace().collect::<Vec<_>>().join(" ");
    let int = |bits: u8| Kind::Int { bits, unsigned };
    let mysql = matches!(server, ConnectionKind::MySql | ConnectionKind::MariaDb);
    // Firebird writes the character set and the sub type of a blob after the type: `varchar(30) character set utf8`,
    // `blob sub_type text` (1) or `binary` (0).
    if server == ConnectionKind::Firebird {
        if let Some(sub_type) = base.strip_prefix("blob sub_type ") {
            let sub_type = sub_type.split_whitespace().next().unwrap_or_default();
            return if matches!(sub_type, "text" | "1") { Kind::Text } else { Kind::Bytes };
        }
    }
    let base = if server == ConnectionKind::Firebird {
        base.split(" character set ").next().unwrap_or(&base).to_owned()
    } else {
        base
    };
    // Db2 keeps bytes in character types marked `for bit data`.
    if base.ends_with("for bit data") {
        return Kind::Bytes;
    }
    match base.as_str() {
        "tinyint" if mysql && args == "1" => Kind::Bool,
        // One bit is a flag; `bit(n)` is a string of bits in PostgreSQL (like `varbit`) and bytes in MySQL.
        "bool" | "boolean" => Kind::Bool,
        "bit" if args.is_empty() || args == "1" => Kind::Bool,
        "bit" if mysql => Kind::Bytes,
        "bit" => Kind::Text,
        "int8" if server == ConnectionKind::ClickHouse => int(8),
        "tinyint" if mysql || server == ConnectionKind::Trino => int(8),
        "tinyint" => int(16),
        "smallint" | "int2" | "smallserial" | "serial2" | "year" | "int16" | "uint16" => Kind::Int { bits: 16, unsigned: unsigned || base == "uint16" },
        "int" | "integer" | "int4" | "mediumint" | "serial" | "serial4" | "int32" | "uint32" | "pls_integer" | "binary_integer" => {
            if server == ConnectionKind::Sqlite && matches!(base.as_str(), "int" | "integer") {
                int(64)
            } else {
                Kind::Int { bits: 32, unsigned: unsigned || base == "uint32" }
            }
        }
        "bigint" | "int8" | "bigserial" | "serial8" | "int64" | "uint64" | "ubigint" => Kind::Int { bits: 64, unsigned: unsigned || matches!(base.as_str(), "uint64" | "ubigint") },
        "uint8" | "utinyint" => Kind::Int { bits: 8, unsigned: true },
        "int128" | "uint128" | "int256" | "uint256" | "hugeint" | "uhugeint" => Kind::Decimal,
        "usmallint" => Kind::Int { bits: 16, unsigned: true },
        "uinteger" => Kind::Int { bits: 32, unsigned: true },
        "real" if server == ConnectionKind::Sqlite => Kind::Float64,
        "real" | "float4" | "float32" | "binary_float" => Kind::Float32,
        "float" if mysql => Kind::Float32,
        "float" | "double" | "double precision" | "float8" | "float64" | "binary_double" => Kind::Float64,
        "numeric" | "decimal" | "dec" | "decfloat" | "money" | "smallmoney" | "number" | "decimal32" | "decimal64" | "decimal128" | "decimal256" | "bignumeric" => decimal_or_int(&base, &args, server),
        "text" | "varchar" | "char" | "character varying" | "character" | "graphic" | "vargraphic" | "long varchar" | "long vargraphic" | "dbclob" | "bpchar" | "nvarchar" | "nchar" | "ntext" | "varchar2" | "nvarchar2" | "clob" | "nclob" | "tinytext" | "mediumtext" | "longtext" | "string" | "fixedstring" | "enum" | "enum8" | "enum16" | "set" | "citext" | "name" | "xml" | "inet" | "cidr" | "macaddr" | "interval" | "long" | "rowid" | "urowid" | "sysname" | "ltree" | "tsvector" | "bit varying" | "varbit" => Kind::Text,
        "bytea" | "blob" | "tinyblob" | "mediumblob" | "longblob" | "binary" | "varbinary" | "image" | "raw" | "long raw" | "bfile" | "bytes" => Kind::Bytes,
        "date" | "date32" => Kind::Date,
        "time" | "time without time zone" | "time with time zone" | "timetz" => Kind::Time,
        "timestamp" | "timestamp without time zone" | "datetime" | "datetime2" | "smalldatetime" | "datetime64" | "timestamp_s" | "timestamp_ms" | "timestamp_ns" => Kind::DateTime,
        "timestamptz" | "timestamp with time zone" | "datetimeoffset" | "timestamp with local time zone" | "timestamp_tz" => Kind::DateTimeTz,
        "uuid" | "uniqueidentifier" => Kind::Uuid,
        "json" | "jsonb" | "object('json')" | "variant" | "struct" | "map" | "row" => Kind::Json,
        "ipaddress" => Kind::Text,
        other => {
            // Oracle writes the precision after the name: `timestamp(6) with time zone`.
            if other.starts_with("timestamp") && other.contains("time zone") {
                return Kind::DateTimeTz;
            }
            if other.starts_with("timestamp") || other.starts_with("datetime") {
                return Kind::DateTime;
            }
            if other.starts_with("interval") {
                return Kind::Text;
            }
            affinity(other)
        }
    }
}

/// Elasticsearch and OpenSearch: the type names of a mapping or of a SQL reply, as the driver labels them.
fn classify_search(lower: &str) -> Kind {
    match lower {
        "keyword" | "text" | "string" | "ip" | "constant_keyword" | "wildcard" | "match_only_text" | "version" | "search_as_you_type" => Kind::Text,
        "boolean" | "bool" => Kind::Bool,
        "byte" | "tinyint" => Kind::Int { bits: 8, unsigned: false },
        "short" | "smallint" => Kind::Int { bits: 16, unsigned: false },
        "integer" | "int" => Kind::Int { bits: 32, unsigned: false },
        "long" | "bigint" => Kind::Int { bits: 64, unsigned: false },
        "unsigned_long" => Kind::Int { bits: 64, unsigned: true },
        "float" | "half_float" => Kind::Float32,
        "double" | "scaled_float" => Kind::Float64,
        "date" | "datetime" | "date_nanos" | "timestamp" => Kind::DateTimeTz,
        "binary" => Kind::Bytes,
        _ => Kind::Other,
    }
}

/// DynamoDB's types as the driver labels them: a number is exact decimal text, a map a JSON object, a list and a set
/// arrays; `mixed` and `null` name no one type.
fn classify_dynamodb(lower: &str) -> Kind {
    match lower {
        "string" => Kind::Text,
        "decimal" => Kind::Decimal,
        "boolean" => Kind::Bool,
        "binary" => Kind::Bytes,
        "map" => Kind::Json,
        "list" => Kind::Array(Box::new(Kind::Json)),
        "set<string>" => Kind::Array(Box::new(Kind::Text)),
        "set<decimal>" => Kind::Array(Box::new(Kind::Decimal)),
        "set<binary>" => Kind::Array(Box::new(Kind::Bytes)),
        _ => Kind::Other,
    }
}

/// A CQL type as the driver reports it (`frozen<list<text>>`, `map<text, int>`, `tuple<..>`, `vector<float, 3>`, a user-defined type
/// by its name): a list or a set is an array, a map a JSON object, the rest a text.
fn classify_cql(text: &str, lower: &str) -> Kind {
    if let Some(inner) = lower.strip_prefix("frozen<").and_then(|rest| rest.strip_suffix('>')) {
        return classify_cql(&text[7..7 + inner.len()], inner);
    }
    for collection in ["list<", "set<"] {
        if let Some(inner) = lower.strip_prefix(collection).and_then(|rest| rest.strip_suffix('>')) {
            let start = collection.len();
            return Kind::Array(Box::new(classify_cql(&text[start..start + inner.len()], inner)));
        }
    }
    if lower.starts_with("map<") {
        return Kind::Json;
    }
    if lower.starts_with("tuple<") || lower.starts_with("vector<") {
        return Kind::Other;
    }
    match lower {
        "ascii" | "text" | "varchar" | "inet" | "duration" => Kind::Text,
        "boolean" => Kind::Bool,
        "tinyint" => Kind::Int { bits: 8, unsigned: false },
        "smallint" => Kind::Int { bits: 16, unsigned: false },
        "int" => Kind::Int { bits: 32, unsigned: false },
        "bigint" | "counter" => Kind::Int { bits: 64, unsigned: false },
        "float" => Kind::Float32,
        "double" => Kind::Float64,
        "decimal" | "varint" => Kind::Decimal,
        "blob" => Kind::Bytes,
        "uuid" | "timeuuid" => Kind::Uuid,
        "date" => Kind::Date,
        "time" => Kind::Time,
        "timestamp" => Kind::DateTimeTz,
        _ => Kind::Other,
    }
}

/// An exact number: an integer when its scale is 0 (`NUMBER(10,0)`, `NUMBER(10)`) and the digits fit, else a decimal.
fn decimal_or_int(base: &str, args: &str, server: ConnectionKind) -> Kind {
    if server != ConnectionKind::Oracle || base != "number" {
        return Kind::Decimal;
    }
    let mut parts = args.split(',').map(str::trim);
    let precision = parts.next().and_then(|part| part.parse::<u32>().ok());
    let scale = parts.next().map_or(Some(0), |part| part.parse::<i32>().ok());
    match (precision, scale) {
        (Some(precision), Some(0)) if precision <= 4 => Kind::Int { bits: 16, unsigned: false },
        (Some(precision), Some(0)) if precision <= 9 => Kind::Int { bits: 32, unsigned: false },
        (Some(precision), Some(0)) if precision <= 18 => Kind::Int { bits: 64, unsigned: false },
        _ => Kind::Decimal,
    }
}

/// SQLite's rules for a declared type it has no name for (and a fair guess for the others): by what the text contains.
fn affinity(name: &str) -> Kind {
    if name.contains("int") {
        Kind::Int { bits: 64, unsigned: false }
    } else if name.contains("char") || name.contains("clob") || name.contains("text") {
        Kind::Text
    } else if name.contains("blob") {
        Kind::Bytes
    } else if name.contains("real") || name.contains("floa") || name.contains("doub") {
        Kind::Float64
    } else if name.contains("bool") {
        Kind::Bool
    } else if name.contains("date") || name.contains("time") {
        Kind::DateTime
    } else if name.contains("dec") || name.contains("num") {
        Kind::Decimal
    } else {
        Kind::Other
    }
}

/// A type as `language` writes it.
pub(super) struct Mapped {
    /// With the nullability applied.
    pub(super) text: String,
    /// Without it.
    pub(super) base: String,
    /// What the language has to import for it: `(module, name)`, or `("", path)` for a plain import line.
    pub(super) imports: Vec<(&'static str, &'static str)>,
}

/// The type `kind` is written as in `language`, optional when `nullable`.
pub(super) fn map(language: Language, kind: &Kind, nullable: bool) -> Mapped {
    let mut imports = Vec::new();
    let base = base_type(language, kind, nullable, &mut imports);
    let text = if nullable { optional(language, kind, &base, &mut imports) } else { base.clone() };
    Mapped { text, base, imports }
}

/// How `language` says a value may be missing.
fn optional(language: Language, kind: &Kind, base: &str, imports: &mut Vec<(&'static str, &'static str)>) -> String {
    match language {
        Language::Rust => format!("Option<{base}>"),
        // A slice and a raw message are nil by themselves.
        Language::Go if matches!(kind, Kind::Array(_) | Kind::Bytes | Kind::Json) => base.to_owned(),
        Language::Go => format!("*{base}"),
        Language::TypeScript => format!("{base} | null"),
        Language::PythonDataclass | Language::PythonPydantic => {
            imports.push(("typing", "Optional"));
            format!("Optional[{base}]")
        }
        // The boxed type of a Java record's primitive is chosen in `base_type`.
        Language::Java => base.to_owned(),
        Language::CSharp | Language::Kotlin => format!("{base}?"),
    }
}

fn base_type(language: Language, kind: &Kind, nullable: bool, imports: &mut Vec<(&'static str, &'static str)>) -> String {
    let mut import = |module: &'static str, name: &'static str| imports.push((module, name));
    match language {
        Language::Rust => match kind {
            Kind::Int { bits, unsigned } => format!("{}{bits}", if *unsigned { "u" } else { "i" }),
            Kind::Float32 => "f32".into(),
            Kind::Float64 => "f64".into(),
            Kind::Decimal => "rust_decimal::Decimal".into(),
            Kind::Bool => "bool".into(),
            Kind::Text | Kind::Other => "String".into(),
            Kind::Bytes => "Vec<u8>".into(),
            Kind::Date => "chrono::NaiveDate".into(),
            Kind::Time => "chrono::NaiveTime".into(),
            Kind::DateTime => "chrono::NaiveDateTime".into(),
            Kind::DateTimeTz => "chrono::DateTime<chrono::Utc>".into(),
            Kind::Uuid => "uuid::Uuid".into(),
            Kind::Json => "serde_json::Value".into(),
            Kind::Array(inner) => format!("Vec<{}>", base_type(language, inner, false, imports)),
        },
        Language::Go => match kind {
            Kind::Int { bits, unsigned } => format!("{}int{}", if *unsigned { "u" } else { "" }, (*bits).max(16)),
            Kind::Float32 => "float32".into(),
            Kind::Float64 => "float64".into(),
            Kind::Decimal | Kind::Text | Kind::Uuid => "string".into(),
            Kind::Bool => "bool".into(),
            Kind::Bytes => "[]byte".into(),
            Kind::Date | Kind::Time | Kind::DateTime | Kind::DateTimeTz => {
                import("", "time");
                "time.Time".into()
            }
            Kind::Json => {
                import("", "encoding/json");
                "json.RawMessage".into()
            }
            Kind::Array(inner) => format!("[]{}", base_type(language, inner, false, imports)),
            Kind::Other => "any".into(),
        },
        Language::TypeScript => match kind {
            Kind::Int { .. } | Kind::Float32 | Kind::Float64 => "number".into(),
            Kind::Decimal | Kind::Text | Kind::Uuid | Kind::Date | Kind::Time | Kind::DateTime | Kind::DateTimeTz => "string".into(),
            Kind::Bool => "boolean".into(),
            Kind::Bytes => "Uint8Array".into(),
            Kind::Json | Kind::Other => "unknown".into(),
            Kind::Array(inner) => format!("{}[]", base_type(language, inner, false, imports)),
        },
        Language::PythonDataclass | Language::PythonPydantic => match kind {
            Kind::Int { .. } => "int".into(),
            Kind::Float32 | Kind::Float64 => "float".into(),
            Kind::Decimal => {
                import("decimal", "Decimal");
                "Decimal".into()
            }
            Kind::Bool => "bool".into(),
            Kind::Text => "str".into(),
            Kind::Bytes => "bytes".into(),
            Kind::Date => {
                import("datetime", "date");
                "date".into()
            }
            Kind::Time => {
                import("datetime", "time");
                "time".into()
            }
            Kind::DateTime | Kind::DateTimeTz => {
                import("datetime", "datetime");
                "datetime".into()
            }
            Kind::Uuid => {
                import("uuid", "UUID");
                "UUID".into()
            }
            Kind::Json | Kind::Other => {
                import("typing", "Any");
                "Any".into()
            }
            Kind::Array(inner) => format!("list[{}]", base_type(language, inner, false, imports)),
        },
        Language::Java => match kind {
            Kind::Int { bits, unsigned } => match (bits, unsigned, nullable) {
                (64, true, _) => {
                    import("", "java.math.BigInteger");
                    "BigInteger".into()
                }
                (32, true, false) | (64, false, false) => "long".into(),
                (32, true, true) | (64, false, true) => "Long".into(),
                (32, false, false) | (16, true, false) => "int".into(),
                (32, false, true) | (16, true, true) => "Integer".into(),
                (_, _, false) => "short".into(),
                (_, _, true) => "Short".into(),
            },
            Kind::Float32 => if nullable { "Float" } else { "float" }.into(),
            Kind::Float64 => if nullable { "Double" } else { "double" }.into(),
            Kind::Decimal => {
                import("", "java.math.BigDecimal");
                "BigDecimal".into()
            }
            Kind::Bool => if nullable { "Boolean" } else { "boolean" }.into(),
            Kind::Text | Kind::Json => "String".into(),
            Kind::Bytes => "byte[]".into(),
            Kind::Date => {
                import("", "java.time.LocalDate");
                "LocalDate".into()
            }
            Kind::Time => {
                import("", "java.time.LocalTime");
                "LocalTime".into()
            }
            Kind::DateTime => {
                import("", "java.time.LocalDateTime");
                "LocalDateTime".into()
            }
            Kind::DateTimeTz => {
                import("", "java.time.OffsetDateTime");
                "OffsetDateTime".into()
            }
            Kind::Uuid => {
                import("", "java.util.UUID");
                "UUID".into()
            }
            Kind::Array(inner) => {
                import("", "java.util.List");
                format!("List<{}>", base_type(language, inner, true, imports))
            }
            Kind::Other => "Object".into(),
        },
        Language::CSharp => match kind {
            Kind::Int { bits, unsigned } => match (bits, unsigned) {
                (8 | 16, false) => "short",
                (8 | 16, true) => "ushort",
                (32, false) => "int",
                (32, true) => "uint",
                (_, false) => "long",
                (_, true) => "ulong",
            }
            .into(),
            Kind::Float32 => "float".into(),
            Kind::Float64 => "double".into(),
            Kind::Decimal => "decimal".into(),
            Kind::Bool => "bool".into(),
            Kind::Text | Kind::Json => "string".into(),
            Kind::Bytes => "byte[]".into(),
            Kind::Date => {
                import("", "System");
                "DateOnly".into()
            }
            Kind::Time => {
                import("", "System");
                "TimeOnly".into()
            }
            Kind::DateTime => {
                import("", "System");
                "DateTime".into()
            }
            Kind::DateTimeTz => {
                import("", "System");
                "DateTimeOffset".into()
            }
            Kind::Uuid => {
                import("", "System");
                "Guid".into()
            }
            Kind::Array(inner) => {
                import("", "System.Collections.Generic");
                format!("List<{}>", base_type(language, inner, false, imports))
            }
            Kind::Other => "object".into(),
        },
        Language::Kotlin => match kind {
            Kind::Int { bits, unsigned } => match (bits, unsigned) {
                (8 | 16, false) => "Short",
                (8 | 16, true) => "UShort",
                (32, false) => "Int",
                (32, true) => "UInt",
                (_, false) => "Long",
                (_, true) => "ULong",
            }
            .into(),
            Kind::Float32 => "Float".into(),
            Kind::Float64 => "Double".into(),
            Kind::Decimal => {
                import("", "java.math.BigDecimal");
                "BigDecimal".into()
            }
            Kind::Bool => "Boolean".into(),
            Kind::Text | Kind::Json => "String".into(),
            Kind::Bytes => "ByteArray".into(),
            Kind::Date => {
                import("", "java.time.LocalDate");
                "LocalDate".into()
            }
            Kind::Time => {
                import("", "java.time.LocalTime");
                "LocalTime".into()
            }
            Kind::DateTime => {
                import("", "java.time.LocalDateTime");
                "LocalDateTime".into()
            }
            Kind::DateTimeTz => {
                import("", "java.time.OffsetDateTime");
                "OffsetDateTime".into()
            }
            Kind::Uuid => {
                import("", "java.util.UUID");
                "UUID".into()
            }
            Kind::Array(inner) => format!("List<{}>", base_type(language, inner, false, imports)),
            Kind::Other => "Any".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ConnectionKind::*;

    fn kind(raw: &str, server: ConnectionKind) -> Kind {
        classify(raw, server)
    }

    #[test]
    fn postgres_types_are_read_by_their_base_name_and_their_arguments_are_ignored() {
        assert_eq!(kind("integer", PostgreSql), Kind::Int { bits: 32, unsigned: false });
        assert_eq!(kind("bigint", PostgreSql), Kind::Int { bits: 64, unsigned: false });
        assert_eq!(kind("character varying(255)", PostgreSql), Kind::Text);
        assert_eq!(kind("numeric(10,2)", PostgreSql), Kind::Decimal);
        assert_eq!(kind("timestamp without time zone", PostgreSql), Kind::DateTime);
        assert_eq!(kind("timestamp with time zone", PostgreSql), Kind::DateTimeTz);
        assert_eq!(kind("timestamp(3) with time zone", PostgreSql), Kind::DateTimeTz);
        assert_eq!(kind("uuid", PostgreSql), Kind::Uuid);
        assert_eq!(kind("jsonb", PostgreSql), Kind::Json);
        assert_eq!(kind("bytea", PostgreSql), Kind::Bytes);
        assert_eq!(kind("boolean", PostgreSql), Kind::Bool);
        assert_eq!(kind("double precision", PostgreSql), Kind::Float64);
        assert_eq!(kind("integer[]", PostgreSql), Kind::Array(Box::new(Kind::Int { bits: 32, unsigned: false })));
        assert_eq!(kind("_text", PostgreSql), Kind::Array(Box::new(Kind::Text)));
    }

    #[test]
    fn mysql_reads_unsigned_and_the_boolean_that_is_a_tinyint_of_one() {
        assert_eq!(kind("bigint unsigned", MySql), Kind::Int { bits: 64, unsigned: true });
        assert_eq!(kind("int(11)", MySql), Kind::Int { bits: 32, unsigned: false });
        assert_eq!(kind("tinyint(1)", MySql), Kind::Bool);
        assert_eq!(kind("tinyint(4)", MariaDb), Kind::Int { bits: 8, unsigned: false });
        assert_eq!(kind("float", MySql), Kind::Float32);
        assert_eq!(kind("float", Mssql), Kind::Float64);
        assert_eq!(kind("datetime", MySql), Kind::DateTime);
        assert_eq!(kind("enum('a','b')", MySql), Kind::Text);
        assert_eq!(kind("decimal(10,2)", MySql), Kind::Decimal);
    }

    #[test]
    fn sqlite_integers_are_64_bit_and_an_unknown_declared_type_follows_the_affinity_rules() {
        assert_eq!(kind("INTEGER", Sqlite), Kind::Int { bits: 64, unsigned: false });
        assert_eq!(kind("VARCHAR(20)", Sqlite), Kind::Text);
        assert_eq!(kind("UNSIGNED BIG INT", Sqlite), Kind::Int { bits: 64, unsigned: false }, "SQLite stores signed 64-bit integers");
        assert_eq!(kind("BLOB", Sqlite), Kind::Bytes);
        assert_eq!(kind("REAL", Sqlite), Kind::Float64, "SQLite's REAL is an 8-byte float");
        assert_eq!(kind("REAL", PostgreSql), Kind::Float32);
        assert_eq!(kind("NVARCHAR", Sqlite), Kind::Text);
        assert_eq!(kind("MYSTERY", Sqlite), Kind::Other);
    }

    #[test]
    fn clickhouse_wrappers_are_peeled_off_and_say_nullable() {
        assert_eq!(kind("Nullable(String)", ClickHouse), Kind::Text);
        assert!(wrapped_nullable("Nullable(String)") && wrapped_nullable("LowCardinality(Nullable(String))"));
        assert!(!wrapped_nullable("LowCardinality(String)"));
        assert_eq!(kind("UInt64", ClickHouse), Kind::Int { bits: 64, unsigned: true });
        assert_eq!(kind("Array(Nullable(Int32))", ClickHouse), Kind::Array(Box::new(Kind::Int { bits: 32, unsigned: false })));
        assert_eq!(kind("DateTime64(3)", ClickHouse), Kind::DateTime);
        assert_eq!(kind("Int128", ClickHouse), Kind::Decimal);
        assert_eq!(kind("UUID", ClickHouse), Kind::Uuid);
    }

    #[test]
    fn only_a_bit_of_one_is_a_flag_a_longer_bit_column_is_not() {
        assert_eq!(kind("bit", PostgreSql), Kind::Bool);
        assert_eq!(kind("bit(1)", PostgreSql), Kind::Bool);
        assert_eq!(kind("BIT(1)", MySql), Kind::Bool);
        assert_eq!(kind("bit(8)", PostgreSql), Kind::Text, "a string of bits, like varbit");
        assert_eq!(kind("bit(8)", MySql), Kind::Bytes);
        assert_eq!(kind("bit(64)", MariaDb), Kind::Bytes);
    }

    #[test]
    fn sql_server_and_oracle_names_are_read() {
        assert_eq!(kind("nvarchar(50)", Mssql), Kind::Text);
        assert_eq!(kind("bit", Mssql), Kind::Bool);
        assert_eq!(kind("datetime2", Mssql), Kind::DateTime);
        assert_eq!(kind("datetimeoffset", Mssql), Kind::DateTimeTz);
        assert_eq!(kind("uniqueidentifier", Mssql), Kind::Uuid);
        assert_eq!(kind("money", Mssql), Kind::Decimal);
        assert_eq!(kind("NUMBER(10,0)", Oracle), Kind::Int { bits: 64, unsigned: false });
        assert_eq!(kind("NUMBER(5)", Oracle), Kind::Int { bits: 32, unsigned: false });
        assert_eq!(kind("NUMBER(10,2)", Oracle), Kind::Decimal);
        assert_eq!(kind("NUMBER", Oracle), Kind::Decimal);
        assert_eq!(kind("VARCHAR2(30)", Oracle), Kind::Text);
        assert_eq!(kind("TIMESTAMP(6)", Oracle), Kind::DateTime);
        assert_eq!(kind("TIMESTAMP(6) WITH TIME ZONE", Oracle), Kind::DateTimeTz);
        assert_eq!(kind("CLOB", Oracle), Kind::Text);
        assert_eq!(kind("RAW(16)", Oracle), Kind::Bytes);
        assert_eq!(kind("VARCHAR(16) FOR BIT DATA", Db2), Kind::Bytes);
        assert_eq!(kind("VARGRAPHIC(20)", Db2), Kind::Text);
        assert_eq!(kind("DBCLOB(1M)", Db2), Kind::Text);
        assert_eq!(kind("DECFLOAT(34)", Db2), Kind::Decimal);
        assert_eq!(kind("TIMESTAMP(12)", Db2), Kind::DateTime);
        // Firebird writes the character set and the blob's sub type after the type.
        assert_eq!(kind("VARCHAR(30) CHARACTER SET UTF8", Firebird), Kind::Text);
        assert_eq!(kind("BLOB SUB_TYPE TEXT", Firebird), Kind::Text);
        assert_eq!(kind("BLOB SUB_TYPE TEXT CHARACTER SET UTF8", Firebird), Kind::Text);
        assert_eq!(kind("BLOB SUB_TYPE BINARY", Firebird), Kind::Bytes);
        assert_eq!(kind("VARBINARY(16)", Firebird), Kind::Bytes);
        assert_eq!(kind("NUMERIC(10,2)", Firebird), Kind::Decimal);
        assert_eq!(kind("INT128", Firebird), Kind::Decimal);
        assert_eq!(kind("DOUBLE PRECISION", Firebird), Kind::Float64);
        assert_eq!(kind("TIMESTAMP WITH TIME ZONE", Firebird), Kind::DateTimeTz);
        assert_eq!(kind("BOOLEAN", Firebird), Kind::Bool);
        // Trino: the labels of the driver after the type, the precision before `with time zone`, `row` and `array(..)`.
        assert_eq!(kind("timestamp(3) with time zone (utc)", Trino), Kind::DateTimeTz);
        assert_eq!(kind("timestamp(6)", Trino), Kind::DateTime);
        assert_eq!(kind("decimal(38,2)", Trino), Kind::Decimal);
        assert_eq!(kind("varchar(20)", Trino), Kind::Text);
        assert_eq!(kind("tinyint", Trino), Kind::Int { bits: 8, unsigned: false });
        assert_eq!(kind("row(a bigint, b varchar)", Trino), Kind::Json);
        assert_eq!(kind("array(bigint)", Trino), Kind::Array(Box::new(Kind::Int { bits: 64, unsigned: false })));
        assert_eq!(kind("hyperloglog (read-only)", Trino), Kind::Other);
        // Elasticsearch: the mapping's names, with the driver's `(utc)` and `(read-only)` labels.
        assert_eq!(kind("keyword", Elasticsearch), Kind::Text);
        assert_eq!(kind("long", Elasticsearch), Kind::Int { bits: 64, unsigned: false });
        assert_eq!(kind("unsigned_long", Elasticsearch), Kind::Int { bits: 64, unsigned: true });
        assert_eq!(kind("scaled_float", Elasticsearch), Kind::Float64);
        assert_eq!(kind("date (utc)", Elasticsearch), Kind::DateTimeTz);
        assert_eq!(kind("geo_point (read-only)", Elasticsearch), Kind::Other);
        assert_eq!(kind("nested (read-only)", Elasticsearch), Kind::Other);
        assert_eq!(kind("decimal", Dynamodb), Kind::Decimal);
        assert_eq!(kind("set<string>", Dynamodb), Kind::Array(Box::new(Kind::Text)));
        assert_eq!(kind("map", Dynamodb), Kind::Json);
        assert_eq!(kind("mixed", Dynamodb), Kind::Other);
        // Cassandra: the labels of the driver after the type, `frozen<..>`, `list<..>` and `set<..>` as arrays, a map as JSON.
        assert_eq!(kind("timestamp (utc)", Cassandra), Kind::DateTimeTz);
        assert_eq!(kind("counter (read-only)", Cassandra), Kind::Int { bits: 64, unsigned: false });
        assert_eq!(kind("float", Cassandra), Kind::Float32);
        assert_eq!(kind("varint", Cassandra), Kind::Decimal);
        assert_eq!(kind("timeuuid", Cassandra), Kind::Uuid);
        assert_eq!(kind("ascii", Cassandra), Kind::Text);
        assert_eq!(kind("frozen<list<int>> (read-only)", Cassandra), Kind::Array(Box::new(Kind::Int { bits: 32, unsigned: false })));
        assert_eq!(kind("set<text> (read-only)", Cassandra), Kind::Array(Box::new(Kind::Text)));
        assert_eq!(kind("map<text, int> (read-only)", Cassandra), Kind::Json);
        assert_eq!(kind("tuple<int, text> (read-only)", Cassandra), Kind::Other);
        assert_eq!(kind("address (read-only)", Cassandra), Kind::Other);
    }

    #[test]
    fn duckdb_types_are_read() {
        assert_eq!(kind("HUGEINT", DuckDb), Kind::Decimal);
        assert_eq!(kind("VARCHAR", DuckDb), Kind::Text);
        assert_eq!(kind("TIMESTAMP WITH TIME ZONE", DuckDb), Kind::DateTimeTz);
        assert_eq!(kind("INTEGER[]", DuckDb), Kind::Array(Box::new(Kind::Int { bits: 32, unsigned: false })));
        assert_eq!(kind("UTINYINT", DuckDb), Kind::Int { bits: 8, unsigned: true });
    }

    fn written(language: Language, raw: &str, server: ConnectionKind, nullable: bool) -> String {
        map(language, &classify(raw, server), nullable).text
    }

    #[test]
    fn a_nullable_column_is_written_the_way_each_language_says_missing() {
        let cases = [
            (Language::Rust, "Option<i32>", "i32"),
            (Language::Go, "*int32", "int32"),
            (Language::TypeScript, "number | null", "number"),
            (Language::PythonDataclass, "Optional[int]", "int"),
            (Language::PythonPydantic, "Optional[int]", "int"),
            (Language::Java, "Integer", "int"),
            (Language::CSharp, "int?", "int"),
            (Language::Kotlin, "Int?", "Int"),
        ];
        for (language, nullable, required) in cases {
            assert_eq!(written(language, "integer", PostgreSql, true), nullable, "{language:?}");
            assert_eq!(written(language, "integer", PostgreSql, false), required, "{language:?}");
        }
    }

    #[test]
    fn what_a_language_imports_for_a_type_is_reported() {
        let imports = |language, raw| map(language, &classify(raw, PostgreSql), false).imports;
        assert_eq!(imports(Language::Go, "timestamptz"), [("", "time")]);
        assert_eq!(imports(Language::PythonDataclass, "uuid"), [("uuid", "UUID")]);
        assert_eq!(imports(Language::Java, "numeric"), [("", "java.math.BigDecimal")]);
        assert_eq!(imports(Language::Kotlin, "date"), [("", "java.time.LocalDate")]);
        assert_eq!(imports(Language::CSharp, "uuid"), [("", "System")]);
        assert!(imports(Language::Rust, "uuid").is_empty(), "Rust writes the whole path");
        let nullable_python = map(Language::PythonDataclass, &Kind::Text, true).imports;
        assert_eq!(nullable_python, [("typing", "Optional")]);
    }

    #[test]
    fn arrays_json_and_bytes_are_written_per_language() {
        assert_eq!(written(Language::Rust, "text[]", PostgreSql, true), "Option<Vec<String>>");
        assert_eq!(written(Language::Go, "text[]", PostgreSql, true), "[]string");
        assert_eq!(written(Language::Go, "jsonb", PostgreSql, true), "json.RawMessage");
        assert_eq!(written(Language::TypeScript, "integer[]", PostgreSql, true), "number[] | null");
        assert_eq!(written(Language::Java, "integer[]", PostgreSql, false), "List<Integer>");
        assert_eq!(written(Language::Kotlin, "bytea", PostgreSql, false), "ByteArray");
        assert_eq!(written(Language::CSharp, "bytea", PostgreSql, true), "byte[]?");
        assert_eq!(written(Language::PythonPydantic, "jsonb", PostgreSql, false), "Any");
    }

    #[test]
    fn unsigned_and_wide_integers_get_a_type_that_holds_them() {
        assert_eq!(written(Language::Rust, "bigint unsigned", MySql, false), "u64");
        assert_eq!(written(Language::Go, "int unsigned", MySql, false), "uint32");
        assert_eq!(written(Language::Java, "bigint unsigned", MySql, false), "BigInteger");
        assert_eq!(written(Language::Java, "int unsigned", MySql, false), "long");
        assert_eq!(written(Language::Kotlin, "bigint unsigned", MySql, true), "ULong?");
        assert_eq!(written(Language::CSharp, "tinyint unsigned", MySql, false), "ushort");
        assert_eq!(written(Language::Rust, "hugeint", DuckDb, false), "rust_decimal::Decimal");
    }
}
