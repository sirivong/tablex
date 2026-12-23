//! DynamoDB's text language: a PartiQL statement (`SELECT`, `INSERT`, `UPDATE`, `DELETE`) or one of the
//! table commands (`SHOW TABLES`, `DESCRIBE <table>`, `DROP TABLE <table>`). The driver runs what this
//! reads and the agent tools judge a text by it, so what is a read, what is dangerous and what is
//! refused cannot differ between the two.
//!
//! `SELECT` is the only PartiQL statement that reads, and it cannot write, so the first word says
//! whether a statement changes anything. A `SELECT *` of one table or index whose `WHERE` is a chain
//! of `AND`s ([`Browse`], what a table tab runs) is read by the driver itself with `Query` or `Scan`;
//! every other `SELECT` goes to `ExecuteStatement` as it is.

/// One condition of a [`Browse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condition {
    /// The attribute, and the members below it (`address.city`).
    pub path: Vec<String>,
    pub test: Test,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Test {
    /// `=`, `<>`, `<`, `<=`, `>`, `>=`.
    Compare(&'static str, Literal),
    Between(Literal, Literal),
    In(Vec<Literal>),
    BeginsWith(Literal),
    Contains(Literal),
    /// `attribute_exists` / `IS NOT MISSING` (`true`), or their opposites.
    Exists(bool),
    /// `IS NULL` (`false`) or `IS NOT NULL` (`true`).
    Null(bool),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    Text(String),
    /// The digits as typed.
    Number(String),
    Bool(bool),
    Null,
    /// `0x` + hex.
    Binary(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Browse {
    pub table: String,
    pub index: Option<String>,
    pub conditions: Vec<Condition>,
    /// `ORDER BY <attribute>`, and whether it is descending.
    pub order: Option<(String, bool)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Select {
    /// The table after `FROM`, when there is one.
    pub table: Option<String>,
    /// `SELECT *` of the table itself: every row it returns is a whole item.
    pub whole: bool,
    pub filtered: bool,
    /// The names DynamoDB gives the columns of a projection (`SELECT a, b.c FROM`: `a`, `c`); empty for `SELECT *`.
    pub projection: Vec<String>,
    pub browse: Option<Browse>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Statement {
    Select(Select),
    Insert,
    Update,
    Delete,
    ShowTables,
    Describe(String),
    Drop(String),
}

impl Statement {
    pub fn is_read(&self) -> bool {
        matches!(self, Self::Select(_) | Self::ShowTables | Self::Describe(_))
    }

    /// Why the statement needs the user's confirmation, if it does.
    pub fn danger(&self) -> Option<&'static str> {
        match self {
            Self::Delete => Some("DELETE removes an item"),
            Self::Drop(_) => Some("DROP TABLE deletes the table with every item in it"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub statement: Statement,
    /// From the first token to the last: without the comments around it and the `;`.
    pub text: String,
}

/// `(code after "query.", message)`.
pub type Refusal = (&'static str, String);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Word(String),
    /// A `"name"`.
    Name(String),
    /// A `'text'`.
    Text(String),
    Number(String),
    Symbol(String),
}

struct Token {
    kind: Kind,
    start: usize,
    end: usize,
}

fn lex(text: &str) -> Result<Vec<Token>, String> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut at = 0;
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    while at < bytes.len() {
        let (start, byte) = (at, bytes[at]);
        let next = bytes.get(at + 1).copied().unwrap_or(0);
        let kind = match byte {
            b if b.is_ascii_whitespace() => {
                at += 1;
                continue;
            }
            b'-' if next == b'-' => {
                at = text[at..].find('\n').map_or(bytes.len(), |end| at + end + 1);
                continue;
            }
            b'/' if next == b'*' => {
                at = text[at + 2..].find("*/").map(|end| at + 2 + end + 2).ok_or("a comment is not closed")?;
                continue;
            }
            b'\'' | b'"' => {
                let mut value = String::new();
                at += 1;
                loop {
                    let end = text[at..].find(byte as char).ok_or("a quoted text is not closed")?;
                    value.push_str(&text[at..at + end]);
                    at += end + 1;
                    // A doubled quote is the quote itself.
                    if bytes.get(at) != Some(&byte) {
                        break;
                    }
                    value.push(byte as char);
                    at += 1;
                }
                if byte == b'"' {
                    Kind::Name(value)
                } else {
                    Kind::Text(value)
                }
            }
            b if b.is_ascii_digit() || (b == b'.' && next.is_ascii_digit()) => {
                while at < bytes.len()
                    && (bytes[at].is_ascii_alphanumeric()
                        || bytes[at] == b'.'
                        || (matches!(bytes[at], b'+' | b'-') && matches!(bytes[at - 1], b'e' | b'E')))
                {
                    at += 1;
                }
                Kind::Number(text[start..at].to_owned())
            }
            b if word(b) => {
                while at < bytes.len() && word(bytes[at]) {
                    at += 1;
                }
                Kind::Word(text[start..at].to_owned())
            }
            _ => {
                let two = matches!((byte, next), (b'<', b'=' | b'>') | (b'>', b'=') | (b'!', b'='));
                at += if two { 2 } else { 1 };
                Kind::Symbol(text[start..at].to_owned())
            }
        };
        tokens.push(Token { kind, start, end: at });
    }
    Ok(tokens)
}

struct Cursor<'a> {
    tokens: &'a [Token],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn peek(&self) -> Option<&'a Kind> {
        self.tokens.get(self.at).map(|token| &token.kind)
    }

    fn next(&mut self) -> Option<&'a Kind> {
        let kind = self.peek();
        self.at += 1;
        kind
    }

    fn word(&mut self, expected: &str) -> bool {
        let found = matches!(self.peek(), Some(Kind::Word(word)) if word.eq_ignore_ascii_case(expected));
        self.at += usize::from(found);
        found
    }

    fn symbol(&mut self, expected: &str) -> bool {
        let found = matches!(self.peek(), Some(Kind::Symbol(symbol)) if symbol == expected);
        self.at += usize::from(found);
        found
    }

    /// A table, index or attribute name.
    fn name(&mut self) -> Option<String> {
        const KEYWORDS: [&str; 10] = ["select", "from", "where", "and", "or", "not", "order", "by", "between", "in"];
        let name = match self.peek()? {
            Kind::Name(name) => name,
            Kind::Word(word) if !KEYWORDS.iter().any(|keyword| word.eq_ignore_ascii_case(keyword)) => word,
            _ => return None,
        };
        self.at += 1;
        Some(name.clone())
    }

    fn literal(&mut self) -> Option<Literal> {
        let negative = self.symbol("-");
        let literal = match self.next()? {
            Kind::Number(number) if number.starts_with("0x") && !negative => Literal::Binary(number.clone()),
            Kind::Number(number) => {
                let number = if negative { format!("-{number}") } else { number.clone() };
                self::number(&number)?;
                Literal::Number(number)
            }
            _ if negative => return None,
            Kind::Text(text) => Literal::Text(text.clone()),
            Kind::Word(word) if word.eq_ignore_ascii_case("true") => Literal::Bool(true),
            Kind::Word(word) if word.eq_ignore_ascii_case("false") => Literal::Bool(false),
            Kind::Word(word) if word.eq_ignore_ascii_case("null") => Literal::Null,
            _ => return None,
        };
        Some(literal)
    }

    fn path(&mut self) -> Option<Vec<String>> {
        let mut path = vec![self.name()?];
        while self.symbol(".") {
            path.push(self.name()?);
        }
        Some(path)
    }

    fn condition(&mut self) -> Option<Condition> {
        const FUNCTIONS: [&str; 4] = ["begins_with", "contains", "attribute_exists", "attribute_not_exists"];
        let function = match self.peek() {
            Some(Kind::Word(word)) => FUNCTIONS.iter().find(|name| word.eq_ignore_ascii_case(name)),
            _ => None,
        };
        let called = matches!(self.tokens.get(self.at + 1).map(|token| &token.kind), Some(Kind::Symbol(open)) if open == "(");
        if let (Some(function), true) = (function, called) {
            self.at += 2;
            let path = self.path()?;
            let test = match *function {
                "attribute_exists" => Test::Exists(true),
                "attribute_not_exists" => Test::Exists(false),
                _ => {
                    self.symbol(",").then_some(())?;
                    let value = self.literal()?;
                    if *function == "contains" {
                        Test::Contains(value)
                    } else {
                        Test::BeginsWith(value)
                    }
                }
            };
            return self.symbol(")").then_some(Condition { path, test });
        }
        let path = self.path()?;
        let test = if self.word("between") {
            let low = self.literal()?;
            self.word("and").then_some(())?;
            Test::Between(low, self.literal()?)
        } else if self.word("in") {
            let close = if self.symbol("(") {
                ")"
            } else {
                self.symbol("[").then_some("]")?
            };
            let mut values = vec![self.literal()?];
            while self.symbol(",") {
                values.push(self.literal()?);
            }
            self.symbol(close).then_some(Test::In(values))?
        } else if self.word("is") {
            let not = self.word("not");
            if self.word("null") {
                Test::Null(not)
            } else {
                self.word("missing").then_some(Test::Exists(not))?
            }
        } else {
            let operator = match self.next()? {
                Kind::Symbol(symbol) => match symbol.as_str() {
                    "=" => "=",
                    "<>" | "!=" => "<>",
                    "<" => "<",
                    "<=" => "<=",
                    ">" => ">",
                    ">=" => ">=",
                    _ => return None,
                },
                _ => return None,
            };
            Test::Compare(operator, self.literal()?)
        };
        Some(Condition { path, test })
    }
}

/// `SELECT * FROM table[.index] [WHERE a AND b ...] [ORDER BY name [ASC|DESC]]`.
fn browse(tokens: &[Token]) -> Option<Browse> {
    let mut at = Cursor { tokens, at: 0 };
    (at.word("select") && at.symbol("*") && at.word("from")).then_some(())?;
    let table = at.name()?;
    let index = if at.symbol(".") { Some(at.name()?) } else { None };
    let mut conditions = Vec::new();
    if at.word("where") {
        loop {
            conditions.push(at.condition()?);
            if !at.word("and") {
                break;
            }
        }
    }
    let mut order = None;
    if at.word("order") {
        at.word("by").then_some(())?;
        let name = at.name()?;
        let descending = at.word("desc");
        if !descending {
            at.word("asc");
        }
        order = Some((name, descending));
    }
    at.peek().is_none().then_some(Browse { table, index, conditions, order })
}

/// The conditions that make a `Query`'s key condition, by their place among the others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyConditions {
    pub partition: usize,
    /// None, one, or `>=` with `<=`.
    pub sort: Vec<usize>,
}

/// Whether `conditions`, all of which must hold, are a `Query` of the keys `partition` and `sort` (its name, and whether it is
/// a string or binary): `=` on the partition key, and on the sort key nothing, one condition a key condition takes, or `>=`
/// with `<=`. A filter of a `Query` cannot name a key, so whatever else is said of the sort key makes the read a `Scan`.
pub fn key_conditions(partition: &str, sort: Option<(&str, bool)>, conditions: &[Condition]) -> Option<KeyConditions> {
    let on = |name: &str| -> Vec<usize> { (0..conditions.len()).filter(|at| conditions[*at].path.len() == 1 && conditions[*at].path[0] == name).collect() };
    let partition = match on(partition).as_slice() {
        [at] if matches!(conditions[*at].test, Test::Compare("=", _)) => *at,
        _ => return None,
    };
    let prefixed = sort.is_some_and(|(_, prefixed)| prefixed);
    let sort = sort.map(|(name, _)| on(name)).unwrap_or_default();
    let fits = match sort.as_slice() {
        [] => true,
        [at] => match conditions[*at].test {
            Test::Compare("=" | "<" | "<=" | ">" | ">=", _) | Test::Between(..) => true,
            // `begins_with` is no key condition of a number.
            Test::BeginsWith(_) => prefixed,
            _ => false,
        },
        // `>= a AND <= b` is one `BETWEEN`.
        [first, second] => matches!(
            (&conditions[*first].test, &conditions[*second].test),
            (Test::Compare(">=", _), Test::Compare("<=", _)) | (Test::Compare("<=", _), Test::Compare(">=", _))
        ),
        _ => false,
    };
    fits.then_some(KeyConditions { partition, sort })
}

/// The terms of an `AND` chain, the parentheses around a part of it opened; `None` at anything a term cannot be.
fn and_terms(at: &mut Cursor, terms: &mut Vec<Condition>) -> Option<()> {
    loop {
        if at.symbol("(") {
            and_terms(at, terms)?;
            at.symbol(")").then_some(())?;
        } else {
            terms.push(at.condition()?);
        }
        if !at.word("and") {
            return Some(());
        }
    }
}

/// Whether the rows of `sql`, a `SELECT * FROM table` with an optional `WHERE`, can be ordered by the sort key of the table
/// keys `partition` and `sort`: when they are those of a `Query` ([`key_conditions`]), whether the driver plans it (a
/// [`Browse`]) or the server runs the text (parentheses around parts of the `AND` chain). Anything else (`OR`, `NOT`, an
/// index) is not told to be one.
pub fn orders_as_query(sql: &str, partition: &str, sort: (&str, bool)) -> bool {
    let Ok(tokens) = lex(sql) else { return false };
    let mut at = Cursor { tokens: &tokens, at: 0 };
    let mut terms = Vec::new();
    let read = (at.word("select") && at.symbol("*") && at.word("from")).then_some(()).and_then(|()| {
        at.name()?;
        at.word("where").then_some(())?;
        and_terms(&mut at, &mut terms)
    });
    read.is_some() && at.peek().is_none() && key_conditions(partition, Some(sort), &terms).is_some()
}

/// The name DynamoDB gives what one projected path selects: the member at its end (`a.b` and `a['b']` are `b`); where the
/// path goes into a list, the name and the positions there (`d[0]`; `d[1].e` is `d[1]`). A list whose first position is
/// followed by a member does not count (`d[0].e` is `e`). As DynamoDB Local names them.
fn column_name(path: &[Token]) -> Option<String> {
    let mut at = Cursor { tokens: path, at: 0 };
    // Each name of the path, with the list positions right after it.
    let mut steps: Vec<(String, Vec<u64>)> = vec![(at.name()?, Vec::new())];
    loop {
        if at.symbol(".") {
            steps.push((at.name()?, Vec::new()));
        } else if at.symbol("[") {
            match at.next()? {
                Kind::Text(member) => steps.push((member.clone(), Vec::new())),
                Kind::Number(position) => steps.last_mut()?.1.push(position.parse().ok()?),
                _ => return None,
            }
            at.symbol("]").then_some(())?;
        } else {
            break;
        }
    }
    let last = steps.len() - 1;
    let listed = steps.iter().enumerate().find(|(at, (_, positions))| !positions.is_empty() && !(positions[..] == [0] && *at < last));
    Some(match listed {
        Some((_, (name, positions))) => positions.iter().fold(name.clone(), |name, position| format!("{name}[{position}]")),
        None => steps.pop()?.0,
    })
}

fn select(tokens: &[Token]) -> Select {
    let is = |token: &Token, expected: &str| matches!(&token.kind, Kind::Word(word) if word.eq_ignore_ascii_case(expected));
    let from = tokens.iter().position(|token| is(token, "from"));
    let mut at = Cursor { tokens, at: from.map_or(tokens.len(), |from| from + 1) };
    let table = at.name();
    let index = at.symbol(".");
    let star = from == Some(2) && matches!(tokens.get(1).map(|token| &token.kind), Some(Kind::Symbol(star)) if star == "*");
    let listed = tokens.get(1..from.unwrap_or(1)).unwrap_or_default();
    let projection = listed
        .split(|token| matches!(&token.kind, Kind::Symbol(comma) if comma == ","))
        .filter_map(column_name)
        .collect();
    Select {
        projection,
        whole: star && !index && table.is_some(),
        filtered: tokens.iter().any(|token| is(token, "where")),
        browse: browse(tokens),
        table,
    }
}

pub fn parse(sql: &str) -> Result<Parsed, Refusal> {
    let bad = |message: String| ("bad_request", message);
    let mut tokens = lex(sql).map_err(bad)?;
    let semicolon = |token: &Token| matches!(&token.kind, Kind::Symbol(symbol) if symbol == ";");
    let end = tokens.iter().position(semicolon).unwrap_or(tokens.len());
    if tokens[end..].iter().any(|token| !semicolon(token)) {
        return Err(("unsupported", "DynamoDB runs one statement per request: run them one by one".into()));
    }
    tokens.truncate(end);
    let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else {
        return Err(bad("the text contains no statement".into()));
    };
    let text = sql[first.start..last.end].to_owned();
    let word = match &first.kind {
        Kind::Word(word) => word.to_ascii_uppercase(),
        _ => String::new(),
    };
    // A table name is one quoted name, or the rest of the statement (names may hold `.` and `-`).
    let table_after = |words: usize| -> Option<String> {
        match tokens.get(words..)? {
            [Token { kind: Kind::Name(name), .. }] => Some(name.clone()),
            [first, ..] => {
                let name = &sql[first.start..last.end];
                let valid = name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
                valid.then(|| name.to_owned())
            }
            [] => None,
        }
    };
    let second_is = |expected: &str| {
        matches!(tokens.get(1).map(|token| &token.kind), Some(Kind::Word(word)) if word.eq_ignore_ascii_case(expected))
    };
    let statement = match word.as_str() {
        "SELECT" => Statement::Select(select(&tokens)),
        "INSERT" => Statement::Insert,
        "UPDATE" => Statement::Update,
        "DELETE" => Statement::Delete,
        "SHOW" | "LIST" if tokens.len() == 2 && second_is("tables") => Statement::ShowTables,
        "DESCRIBE" | "DESC" => {
            let at = if tokens.len() > 2 && second_is("table") { 2 } else { 1 };
            Statement::Describe(table_after(at).ok_or_else(|| bad("DESCRIBE takes one table name".into()))?)
        }
        "DROP" if second_is("table") => {
            Statement::Drop(table_after(2).ok_or_else(|| bad("DROP TABLE takes one table name".into()))?)
        }
        _ => {
            return Err((
                "unsupported",
                "DynamoDB takes SELECT, INSERT, UPDATE and DELETE (PartiQL), SHOW TABLES, DESCRIBE <table> and DROP TABLE <table>".into(),
            ))
        }
    };
    Ok(Parsed { statement, text })
}

/// A number as DynamoDB takes it: a sign, digits with an optional point, an optional exponent. The
/// range and the 38 digits of precision are the server's to check.
pub fn number(text: &str) -> Option<&str> {
    let text = text.trim();
    let text = text.strip_prefix('+').unwrap_or(text);
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent.strip_prefix(['+', '-']).unwrap_or(exponent))),
        None => (unsigned, None),
    };
    let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let valid = digits(whole)
        && digits(fraction)
        && !(whole.is_empty() && fraction.is_empty())
        && exponent.is_none_or(|exponent| !exponent.is_empty() && digits(exponent));
    valid.then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn statement(sql: &str) -> Statement {
        parse(sql).unwrap_or_else(|error| panic!("{sql}: {error:?}")).statement
    }

    fn browse_of(sql: &str) -> Option<Browse> {
        match statement(sql) {
            Statement::Select(select) => select.browse,
            other => panic!("{other:?}"),
        }
    }

    fn text(value: &str) -> Literal {
        Literal::Text(value.into())
    }

    #[test]
    fn a_read_orders_by_the_sort_key_only_when_it_is_a_query() {
        let orders = |condition: &str, prefixed: bool| orders_as_query(&format!("SELECT * FROM \"t\" WHERE {condition}"), "pk", ("sk", prefixed));
        for query in [
            "\"pk\" = 'a'",
            "pk='a' AND n > 1",
            "n IN (1, 2) AND \"pk\" = 5",
            "\"pk\" = 'a' AND \"sk\" BETWEEN 1 AND 2 AND n = 'or b'",
            "\"pk\" = 'a' AND sk >= 1 AND sk <= 2",
            "(\"pk\" = 'a') AND n > 1",
            "(\"pk\" = 'a' AND (sk > 1)) AND (n = 1 AND m = 2)",
        ] {
            assert!(orders(query, false), "{query}");
        }
        assert!(orders("pk = 'a' AND begins_with(sk, 'x')", true));
        assert!(!orders("pk = 'a' AND begins_with(sk, 'x')", false));
        for other in [
            "pk >= 'a'",
            "pk <> 'a'",
            "note = 'pk = 1'",
            "\"spk\" = 1",
            "pk.x = 1",
            "pk = 'a' AND sk > 1 AND sk < 5",
            "pk = 'a' AND sk <> 3",
            "pk = 'a' AND sk IN (1, 2)",
            "pk = 'a' AND sk IS NOT NULL",
            "pk = 'a' AND NOT (sk IN (1, 2))",
            "pk = 'a' AND (n = 1 OR n = 2)",
            "pk = 'a' OR pk = 'b'",
            "n = 1 OR pk = 'a' AND m = 2",
            "NOT pk = 'a'",
            "(pk = 'a' AND n = 1",
            "",
        ] {
            assert!(!orders(other, false), "{other}");
        }
    }

    #[test]
    fn the_first_word_says_whether_a_statement_writes() {
        for sql in ["SELECT * FROM t", "  -- c\n select a from \"t\" ;", "/* DELETE */ SELECT 'DROP TABLE x' FROM t", "show tables", "DESCRIBE t"] {
            let statement = statement(sql);
            assert!(statement.is_read() && statement.danger().is_none(), "{sql}");
        }
        for (sql, danger) in [
            ("INSERT INTO t VALUE {'pk':'a'}", false),
            ("UPDATE t SET a=1 WHERE pk='a'", false),
            ("DELETE FROM t WHERE pk='a'", true),
            ("-- harmless looking\ndelete from t", true),
            ("/* c */ DROP TABLE t", true),
        ] {
            let statement = statement(sql);
            assert!(!statement.is_read(), "{sql}");
            assert_eq!(statement.danger().is_some(), danger, "{sql}");
        }
    }

    #[test]
    fn what_is_not_dynamodb_is_refused_before_it_is_sent() {
        for sql in ["ALTER TABLE t ADD x int", "TRUNCATE TABLE t", "GRANT SELECT ON t TO u", "CREATE TABLE t", "WITH x AS (SELECT 1) DELETE FROM t", "(SELECT 1)", "DROP INDEX i", "SHOW TABLES x", "EXISTS (SELECT * FROM t)"] {
            assert_eq!(parse(sql).unwrap_err().0, "unsupported", "{sql}");
        }
        assert_eq!(parse("SELECT 1; DROP TABLE t").unwrap_err().0, "unsupported");
        for sql in ["", "  ;  ", "-- nothing", "SELECT 'open", "SELECT /* open", "DROP TABLE a b", "DESCRIBE"] {
            assert_eq!(parse(sql).unwrap_err().0, "bad_request", "{sql}");
        }
    }

    #[test]
    fn the_table_commands_name_their_table() {
        assert_eq!(statement("DESCRIBE TABLE my-app.users;"), Statement::Describe("my-app.users".into()));
        assert_eq!(statement("desc \"Orders\""), Statement::Describe("Orders".into()));
        assert_eq!(statement("describe table"), Statement::Describe("table".into()));
        assert_eq!(statement("DROP TABLE \"a.b\""), Statement::Drop("a.b".into()));
        assert_eq!(statement("LIST TABLES"), Statement::ShowTables);
        assert_eq!(parse(" select * from t ; ").unwrap().text, "select * from t");
    }

    #[test]
    fn a_table_tab_s_select_is_read_by_the_driver() {
        let browse = browse_of(
            "SELECT * FROM \"orders\"\nWHERE \"pk\" = 'it''s' AND sk >= -2.5 AND address.city <> 'x' AND a BETWEEN 1 AND 3 AND b IN ('x', 'y') AND begins_with(c, 'z') AND contains(\"d e\", 4) AND attribute_exists(f) AND g IS MISSING AND h IS NOT NULL AND i = true AND j = 0x0aff\nORDER BY sk DESC",
        )
        .unwrap();
        assert_eq!((browse.table.as_str(), browse.index, browse.order), ("orders", None, Some(("sk".to_owned(), true))));
        let tests: Vec<_> = browse.conditions.iter().map(|condition| (condition.path.join("/"), condition.test.clone())).collect();
        let number = |n: &str| Literal::Number(n.into());
        assert_eq!(
            tests,
            [
                ("pk".into(), Test::Compare("=", text("it's"))),
                ("sk".into(), Test::Compare(">=", number("-2.5"))),
                ("address/city".into(), Test::Compare("<>", text("x"))),
                ("a".into(), Test::Between(number("1"), number("3"))),
                ("b".into(), Test::In(vec![text("x"), text("y")])),
                ("c".into(), Test::BeginsWith(text("z"))),
                ("d e".into(), Test::Contains(number("4"))),
                ("f".into(), Test::Exists(true)),
                ("g".into(), Test::Exists(false)),
                ("h".into(), Test::Null(true)),
                ("i".into(), Test::Compare("=", Literal::Bool(true))),
                ("j".into(), Test::Compare("=", Literal::Binary("0x0aff".into()))),
            ]
        );
        assert_eq!(browse_of("SELECT * FROM t.by_city WHERE city = 'a'").unwrap().index.as_deref(), Some("by_city"));
    }

    #[test]
    fn anything_else_is_left_to_partiql() {
        for sql in [
            "SELECT a FROM t",
            "SELECT * FROM t WHERE a = 1 OR b = 2",
            "SELECT * FROM t WHERE (a = 1)",
            "SELECT * FROM t WHERE NOT a = 1",
            "SELECT * FROM t WHERE a NOT IN (1)",
            "SELECT * FROM t WHERE a[0] = 1",
            "SELECT * FROM t WHERE a = \"b\"",
            "SELECT * FROM t WHERE size(a) > 1",
            "SELECT * FROM t WHERE a LIKE 'x%'",
            "SELECT * FROM t ORDER BY a, b",
            "SELECT * FROM t LIMIT 1",
        ] {
            assert_eq!(browse_of(sql), None, "{sql}");
        }
        let select = |sql: &str| match statement(sql) {
            Statement::Select(select) => (select.table, select.whole, select.filtered),
            other => panic!("{other:?}"),
        };
        assert_eq!(select("SELECT * FROM t WHERE a = 1 OR b = 2"), (Some("t".into()), true, true));
        assert_eq!(select("SELECT a, b FROM \"t\""), (Some("t".into()), false, false));
        assert_eq!(select("SELECT * FROM t.i"), (Some("t".into()), false, false));
        let projection = |sql: &str| match statement(sql) {
            Statement::Select(select) => select.projection,
            other => panic!("{other:?}"),
        };
        assert_eq!(projection("SELECT a, \"from\", b.c, d[0] FROM t WHERE e = 1"), ["a", "from", "c", "d[0]"]);
        assert!(projection("SELECT * FROM t").is_empty());
        // Each as DynamoDB Local names it.
        for (path, name) in [
            ("d[1].e", "d[1]"),
            ("d[1].f[1]", "d[1]"),
            ("d [ 00 ]", "d[0]"),
            ("\"d\"[0]", "d[0]"),
            ("m.n[0]", "n[0]"),
            ("m.n[0].o", "o"),
            ("m.\"p.q\"", "p.q"),
            ("a['b']", "b"),
            ("a['c'][1]['b']", "c[1]"),
            ("d[0].b", "b"),
            ("d[1].c[0]", "d[1]"),
            ("a.c[0].c[1].b", "c[1]"),
            ("l[0][0]", "l[0][0]"),
            ("l[0][1].b", "l[0][1]"),
            ("l[1].b[1].b", "l[1]"),
        ] {
            assert_eq!(projection(&format!("SELECT {path} FROM t")), [name], "{path}");
        }
    }
}
