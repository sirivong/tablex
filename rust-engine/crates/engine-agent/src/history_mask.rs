//! Password literals of a statement, hidden before the statement is kept in the query history
//! (the history is plain text in the app database and is shown, searched and copied): Redis `AUTH`
//! and `CONFIG SET requirepass`, `ACL SETUSER` password rules, MongoDB `createUser` / `updateUser` `pwd`, and the SQL account
//! statements (`CREATE|ALTER USER|ROLE|LOGIN ... PASSWORD '..'`, `IDENTIFIED BY '..'`, `SET PASSWORD`), and the
//! password and API key strings in the JSON body of an Elasticsearch or OpenSearch console request.
//! DynamoDB's PartiQL has no account or sign-in statement, so it has no password literal of its own.
//! The statement stays readable and runnable-looking: the literal becomes `'***'`.

use engine_driver_kit::sql::{tokens, SqlLexOptions, SqlToken, SqlTokenKind};
use std::borrow::Cow;

/// What stands where a password was.
const MASK: &str = "***";

/// Words that make a statement worth scanning (lowercase): the others cannot carry a password.
/// A JSON escape can spell any of them (`"pass\u0077ord"`), so it is one too.
const HINTS: [&str; 15] = [
    "password", "identified", "auth", "requirepass", "masterauth", "pwd", "createuser", "updateuser", "setuser", "api_key", "hash", "\\u", "token", "secret", "apikey",
];

/// `statement` with every password literal it carries hidden; the text itself when it has none.
pub fn mask_statement(statement: &str) -> Cow<'_, str> {
    let lower = statement.to_ascii_lowercase();
    if !HINTS.iter().any(|hint| lower.contains(hint)) {
        return Cow::Borrowed(statement);
    }
    let mut text = mask_redis(statement);
    if let Some(masked) = mask_mongo(&text) {
        text = masked;
    }
    if let Some(masked) = mask_sql(&text) {
        text = masked;
    }
    if let Some(masked) = mask_search(&text) {
        text = masked;
    }
    if text == statement {
        Cow::Borrowed(statement)
    } else {
        Cow::Owned(text)
    }
}

/// Replaces the byte ranges (ascending, disjoint) of `text` with `with`.
fn replace_ranges(text: &str, ranges: &[std::ops::Range<usize>], with: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for range in ranges {
        out.push_str(&text[copied..range.start]);
        out.push_str(&with(&text[range.clone()]));
        copied = range.end;
    }
    out.push_str(&text[copied..]);
    out
}

// ---- Redis ---------------------------------------------------------------------------------------

/// The ranges of the whitespace-separated arguments of a Redis line (a quoted argument is one).
fn arguments(line: &str) -> Vec<std::ops::Range<usize>> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at].is_ascii_whitespace() {
            at += 1;
            continue;
        }
        let start = at;
        if matches!(bytes[at], b'"' | b'\'') {
            let quote = bytes[at];
            at += 1;
            while at < bytes.len() && bytes[at] != quote {
                at += if bytes[at] == b'\\' { 2 } else { 1 };
            }
            at = (at + 1).min(bytes.len());
        } else {
            while at < bytes.len() && !bytes[at].is_ascii_whitespace() {
                at += 1;
            }
        }
        out.push(start..at);
    }
    out
}

fn mask_redis(statement: &str) -> String {
    let mut out = String::with_capacity(statement.len());
    for line in statement.split_inclusive('\n') {
        let args = arguments(line);
        let word = |index: usize| args.get(index).map(|range| line[range.clone()].to_ascii_lowercase());
        let mut hide: Vec<usize> = Vec::new();
        match word(0).as_deref() {
            // `AUTH password` / `AUTH user password`: the last argument.
            Some("auth") if args.len() >= 2 => hide.push(args.len() - 1),
            // `HELLO 3 AUTH user password`.
            Some("hello") => hide.extend((1..args.len()).filter(|&index| word(index).as_deref() == Some("auth")).map(|index| index + 2)),
            // `MIGRATE host port key db timeout AUTH password` / `AUTH2 user password`.
            Some("migrate") => {
                for index in 1..args.len() {
                    match word(index).as_deref() {
                        Some("auth") => hide.push(index + 1),
                        Some("auth2") => hide.push(index + 2),
                        _ => {}
                    }
                }
            }
            // `CONFIG SET requirepass x [masterauth y ...]`: the value after a password key.
            Some("config") if word(1).as_deref() == Some("set") => {
                for index in 2..args.len() {
                    if matches!(word(index).as_deref(), Some("requirepass" | "masterauth")) && (index - 2) % 2 == 0 {
                        hide.push(index + 1);
                    }
                }
            }
            // `ACL SETUSER user ... >password <password #sha256hex !sha256hex`: every password rule
            // (a rule that adds or removes a password or its hash) after the user name.
            Some("acl") if word(1).as_deref() == Some("setuser") => hide.extend((3..args.len()).filter(|&index| {
                let rule = line[args[index].clone()].trim_start_matches(['"', '\'']);
                rule.starts_with(['>', '<', '#', '!'])
            })),
            _ => {}
        }
        let ranges: Vec<_> = hide.into_iter().filter_map(|index| args.get(index).cloned()).collect();
        out.push_str(&replace_ranges(line, &ranges, |_| format!("'{MASK}'")));
    }
    out
}

// ---- MongoDB -------------------------------------------------------------------------------------

/// The content ranges (inside the quotes) of the string that follows `pwd:` / `"pwd":` in a
/// `createUser` / `updateUser` call, and the second argument of `changeUserPassword(user, pwd)`.
fn mask_mongo(statement: &str) -> Option<String> {
    let lower = statement.to_ascii_lowercase();
    if !["createuser", "updateuser", "changeuserpassword"].iter().any(|word| lower.contains(word)) {
        return None;
    }
    let bytes = statement.as_bytes();
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    let skip_space = |mut at: usize| {
        while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        at
    };
    // The string literal starting at `at`: its content range.
    let literal = |at: usize| -> Option<std::ops::Range<usize>> {
        let quote = *bytes.get(at).filter(|byte| matches!(byte, b'"' | b'\''))?;
        let mut end = at + 1;
        while end < bytes.len() && bytes[end] != quote {
            end += if bytes[end] == b'\\' { 2 } else { 1 };
        }
        (end < bytes.len()).then_some(at + 1..end)
    };
    let mut from = 0;
    while let Some(found) = lower[from..].find("pwd") {
        let start = from + found;
        from = start + 3;
        let boundary = start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let mut after = start + 3;
        if !boundary || bytes.get(after).is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_') {
            continue;
        }
        if matches!(bytes.get(after), Some(b'"' | b'\'')) {
            after += 1;
        }
        after = skip_space(after);
        if bytes.get(after) != Some(&b':') {
            continue;
        }
        if let Some(range) = literal(skip_space(after + 1)) {
            ranges.push(range);
        }
    }
    let mut from = 0;
    while let Some(found) = lower[from..].find("changeuserpassword") {
        let open = skip_space(from + found + "changeuserpassword".len());
        from = open.max(from + 1);
        if bytes.get(open) != Some(&b'(') {
            continue;
        }
        let Some(user) = literal(skip_space(open + 1)) else { continue };
        let comma = skip_space(user.end + 1);
        if bytes.get(comma) != Some(&b',') {
            continue;
        }
        if let Some(range) = literal(skip_space(comma + 1)) {
            ranges.push(range);
        }
    }
    if ranges.is_empty() {
        return None;
    }
    ranges.sort_by_key(|range| range.start);
    ranges.dedup();
    Some(replace_ranges(statement, &ranges, |_| MASK.to_owned()))
}

// ---- SQL -----------------------------------------------------------------------------------------

fn mask_sql(statement: &str) -> Option<String> {
    let scan = tokens(statement, &SqlLexOptions::mysql());
    let toks = &scan.tokens;
    let word = |token: &SqlToken| statement[token.range.clone()].to_ascii_lowercase();
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for part in toks.split(|token| token.kind == SqlTokenKind::Semicolon) {
        let words: Vec<String> = part.iter().take(2).map(|token| if token.kind == SqlTokenKind::Word { word(token) } else { String::new() }).collect();
        let [first, second] = words.as_slice() else { continue };
        let account = matches!(first.as_str(), "create" | "alter" | "grant")
            && (first == "grant" || matches!(second.as_str(), "user" | "role" | "login" | "group"));
        let set_password = first == "set" && second == "password";
        if !account && !set_password {
            continue;
        }
        let mut after_equals = false;
        for (index, token) in part.iter().enumerate() {
            let text = &statement[token.range.clone()];
            if token.kind == SqlTokenKind::Other && text == "=" {
                after_equals = true;
            }
            if token.kind != SqlTokenKind::Quoted || !text.starts_with(['\'', '"']) {
                continue;
            }
            let masked = if set_password {
                after_equals
            } else {
                // The word that introduces the literal, past `=`, `(` and a literal's introducer (`N'x'`).
                let mut before = index;
                let mut name = None;
                while before > 0 {
                    before -= 1;
                    let prior = &part[before];
                    let prior_text = &statement[prior.range.clone()];
                    match prior.kind {
                        SqlTokenKind::Open => {}
                        SqlTokenKind::Other if prior_text == "=" => {}
                        SqlTokenKind::Word if matches!(prior_text.to_ascii_lowercase().as_str(), "n" | "x" | "b" | "e") || prior_text.starts_with('_') => {}
                        SqlTokenKind::Word => {
                            name = Some(prior_text.to_ascii_lowercase());
                            break;
                        }
                        _ => break,
                    }
                }
                name.is_some_and(|name| matches!(name.as_str(), "password" | "old_password" | "passwd" | "by" | "as" | "replace"))
            };
            if masked {
                ranges.push(token.range.clone());
            }
        }
    }
    (!ranges.is_empty()).then(|| replace_ranges(statement, &ranges, |_| format!("'{MASK}'")))
}

// ---- Elasticsearch and OpenSearch ----------------------------------------------------------------

/// The first line of `statement` that is no comment or blank, when it is a console request (a method of the REST API in any case, then a
/// path): the SQL `DELETE FROM` and every other text are not.
fn request_line(statement: &str) -> Option<&str> {
    let line = statement.lines().map(str::trim).find(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with("//"))?;
    let mut words = line.split_whitespace();
    let (method, path) = (words.next()?, words.next()?);
    let method = method.to_ascii_uppercase();
    (matches!(method.as_str(), "GET" | "POST" | "PUT" | "DELETE" | "HEAD") && !(method == "DELETE" && path.eq_ignore_ascii_case("from")) && !path.starts_with('(')).then_some(line)
}

/// Whether a member of this name (any case) holds a secret: a password (also `password_hash`, `current_password`), an API key, a
/// token or a secret, and `hash` in a request to the security plugin (a password hash).
fn secret_member(key: &str, security: bool) -> bool {
    let key = key.to_ascii_lowercase();
    key.contains("password")
        || matches!(key.as_str(), "api_key" | "apikey" | "token" | "secret")
        || key.ends_with("_token")
        || key.ends_with("_secret")
        || key.contains("secret_key")
        || (security && key == "hash")
}

/// A scan of the bytes of a console request for secret members. **Linear**: every byte is looked at a bounded number of times, whatever
/// the text (an array that never closes is read once, not once per `"password":[` that opens inside it); `work` counts the looks, so a
/// test bounds the work and not the clock.
struct Scan<'a> {
    bytes: &'a [u8],
    work: usize,
    /// The bytes before this one are read as part of an array already.
    covered: usize,
    ranges: Vec<std::ops::Range<usize>>,
}

impl Scan<'_> {
    fn skip_space(&mut self, mut at: usize) -> usize {
        while self.bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
            self.work += 1;
        }
        at
    }

    /// The end of the content of the string that opens at `open`: its closing quote, or the end of the text when it never closes.
    fn close(&mut self, open: usize) -> usize {
        let mut end = open + 1;
        while end < self.bytes.len() && self.bytes[end] != b'"' {
            end += if self.bytes[end] == b'\\' { 2 } else { 1 };
            self.work += 1;
        }
        end.min(self.bytes.len())
    }

    /// The content ranges of the strings of the value that starts at `at`: a string, or each string of an array.
    fn secret_value(&mut self, at: usize) {
        match self.bytes.get(at) {
            Some(b'"') => {
                let end = self.close(at);
                self.ranges.push(at + 1..end);
            }
            // An array opened inside one that was read already adds nothing: its strings are in `ranges`.
            Some(b'[') if at >= self.covered => {
                let mut cursor = at + 1;
                while cursor < self.bytes.len() && self.bytes[cursor] != b']' {
                    if self.bytes[cursor] == b'"' {
                        let end = self.close(cursor);
                        self.ranges.push(cursor + 1..end);
                        cursor = end;
                    }
                    cursor += 1;
                    self.work += 1;
                }
                self.covered = cursor;
            }
            _ => {}
        }
    }
}

/// The content of every string value of a member that holds a secret (see [`secret_member`]) in a console request
/// (`PUT _security/user/bob {"password": "..."}`, `_bulk` lines too). The member name is read as JSON, so an escape in it does not
/// hide it; a second pass finds the names again by their text, so a quote missing earlier, or a body that is no JSON, does not
/// hide them either.
fn mask_search(statement: &str) -> Option<String> {
    scan_search(statement).0
}

/// [`mask_search`], and how many looks at a byte it took.
fn scan_search(statement: &str) -> (Option<String>, usize) {
    let Some(line) = request_line(statement) else { return (None, 0) };
    let security = line.to_ascii_lowercase().contains("security");
    let mut scan = Scan { bytes: statement.as_bytes(), work: 0, covered: 0, ranges: Vec::new() };
    // First pass: the strings of the text, in order.
    let mut at = 0;
    while let Some(open) = statement[at..].find('"').map(|found| at + found) {
        let mut end = open + 1;
        while end < scan.bytes.len() && scan.bytes[end] != b'"' {
            end += if scan.bytes[end] == b'\\' { 2 } else { 1 };
            scan.work += 1;
        }
        scan.work += open - at;
        if end >= scan.bytes.len() {
            break;
        }
        at = end + 1;
        let colon = scan.skip_space(at);
        if scan.bytes.get(colon) != Some(&b':') {
            continue;
        }
        let Ok(key) = serde_json::from_str::<String>(&statement[open..=end]) else { continue };
        if secret_member(&key, security) {
            let value = scan.skip_space(colon + 1);
            scan.secret_value(value);
        }
    }
    // Second pass: a name written out, wherever the first pass lost its place. Each run of name characters is one candidate.
    let is_name = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.');
    let mut at = 0;
    while at < scan.bytes.len() {
        scan.work += 1;
        if !is_name(scan.bytes[at]) {
            at += 1;
            continue;
        }
        let start = at;
        while at < scan.bytes.len() && is_name(scan.bytes[at]) {
            at += 1;
            scan.work += 1;
        }
        if start == 0 || scan.bytes[start - 1] != b'"' || scan.bytes.get(at) != Some(&b'"') || !secret_member(&statement[start..at], security) {
            continue;
        }
        let colon = scan.skip_space(at + 1);
        if scan.bytes.get(colon) == Some(&b':') {
            let value = scan.skip_space(colon + 1);
            scan.secret_value(value);
        }
    }
    let work = scan.work;
    let mut ranges = scan.ranges;
    if ranges.is_empty() {
        return (None, work);
    }
    // Ascending and disjoint, as `replace_ranges` takes them.
    ranges.sort_by_key(|range| (range.start, range.end));
    let mut merged: Vec<std::ops::Range<usize>> = Vec::new();
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    (Some(replace_ranges(statement, &merged, |_| MASK.to_owned())), work)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn masked(statement: &str) -> String {
        mask_statement(statement).into_owned()
    }

    #[test]
    fn redis_password_commands_keep_their_shape() {
        assert_eq!(masked("AUTH hunter2"), "AUTH '***'");
        assert_eq!(masked("auth default \"hun ter2\""), "auth default '***'");
        assert_eq!(masked("CONFIG SET requirepass hunter2"), "CONFIG SET requirepass '***'");
        assert_eq!(masked("config set maxmemory 1gb masterauth hunter2"), "config set maxmemory 1gb masterauth '***'");
        assert_eq!(masked("HELLO 3 AUTH default hunter2 SETNAME x"), "HELLO 3 AUTH default '***' SETNAME x");
        assert_eq!(masked("GET auth\nAUTH hunter2\nGET a"), "GET auth\nAUTH '***'\nGET a");
        assert_eq!(masked("CONFIG GET requirepass"), "CONFIG GET requirepass");
    }

    #[test]
    fn redis_acl_setuser_password_rules_are_hidden() {
        assert_eq!(
            masked("ACL SETUSER bob on >hunter2 <old #5e884898da28047151d0e56f8dc6292773603d0d6aabbdd62a11ef721d1542d8 !0a1b ~keys:* +@read"),
            "ACL SETUSER bob on '***' '***' '***' '***' ~keys:* +@read"
        );
        assert_eq!(masked("acl setuser bob reset \">hun ter2\" on"), "acl setuser bob reset '***' on");
        // The user name and the other rules stay, and so do the other ACL commands.
        assert_eq!(masked("ACL SETUSER #weird on ~k +get"), "ACL SETUSER #weird on ~k +get");
        assert_eq!(masked("ACL GETUSER bob"), "ACL GETUSER bob");
    }

    #[test]
    fn mongodb_user_passwords_are_hidden() {
        assert_eq!(
            masked("db.createUser({user: \"a\", pwd: \"hunter2\", roles: []})"),
            "db.createUser({user: \"a\", pwd: \"***\", roles: []})"
        );
        assert_eq!(masked("db.getSiblingDB('x').updateUser('a', { 'pwd' : 'hun\\'ter2' })"), "db.getSiblingDB('x').updateUser('a', { 'pwd' : '***' })");
        assert_eq!(masked("db.changeUserPassword(\"a\", \"hunter2\")"), "db.changeUserPassword(\"a\", \"***\")");
        // Other text with the word `pwd` is data and stays.
        assert_eq!(masked("db.t.insertOne({pwd: \"x\"})"), "db.t.insertOne({pwd: \"x\"})");
    }

    #[test]
    fn sql_account_passwords_are_hidden_and_ordinary_literals_stay() {
        for (statement, expected) in [
            ("ALTER USER 'bob'@'%' IDENTIFIED BY 'hunter2'", "ALTER USER 'bob'@'%' IDENTIFIED BY '***'"),
            ("CREATE USER bob WITH PASSWORD 'hunter2' VALID UNTIL '2030-01-01'", "CREATE USER bob WITH PASSWORD '***' VALID UNTIL '2030-01-01'"),
            ("alter role bob password 'hunter2'; select 'password'", "alter role bob password '***'; select 'password'"),
            ("ALTER USER u IDENTIFIED BY 'new' REPLACE 'old'", "ALTER USER u IDENTIFIED BY '***' REPLACE '***'"),
            ("CREATE USER u IDENTIFIED WITH caching_sha2_password BY 'hunter2'", "CREATE USER u IDENTIFIED WITH caching_sha2_password BY '***'"),
            ("CREATE USER u IDENTIFIED WITH mysql_native_password AS '*HASH'", "CREATE USER u IDENTIFIED WITH mysql_native_password AS '***'"),
            ("SET PASSWORD FOR 'u'@'h' = PASSWORD('hunter2')", "SET PASSWORD FOR 'u'@'h' = PASSWORD('***')"),
            ("SET PASSWORD = 'hunter2'", "SET PASSWORD = '***'"),
            ("ALTER LOGIN u WITH PASSWORD = 'hunter2' OLD_PASSWORD = 'old'", "ALTER LOGIN u WITH PASSWORD = '***' OLD_PASSWORD = '***'"),
            ("SELECT * FROM users WHERE password = 'x' ORDER BY 'a'", "SELECT * FROM users WHERE password = 'x' ORDER BY 'a'"),
        ] {
            assert_eq!(masked(statement), expected);
        }
    }

    /// The scan is linear: what is odd about a text (one long name, arrays that never close) costs a few looks per byte, whatever its
    /// size, so the work is bounded here and not the clock.
    #[test]
    fn the_scan_of_a_console_request_looks_a_bounded_number_of_times_at_each_byte() {
        let long = 64 * 1024;
        for text in [
            format!("POST a/_doc {}", "password".repeat(long / 8)),
            format!("POST a/_doc {}", "\"password\":[".repeat(long / 12)),
            format!("POST a/_doc {}", "\"password\":\"".repeat(long / 12)),
            format!("POST a/_doc {}", "\"password\" ".repeat(long / 11)),
            format!("POST a/_bulk\n{}", "{\"index\":{}}\n{\"token\":\"abcdef\"}\n".repeat(long / 33)),
            format!("POST a/_doc {}", "\"a\\\"".repeat(long / 5)),
        ] {
            let (_, work) = scan_search(&text);
            assert!(work <= 12 * text.len(), "{work} looks at {} bytes", text.len());
        }
    }

    #[test]
    fn elasticsearch_console_passwords_and_api_keys_are_hidden() {
        for (statement, expected) in [
            ("PUT _security/user/bob {\"password\":\"hunter2\",\"roles\":[\"a\"]}", "PUT _security/user/bob {\"password\":\"***\",\"roles\":[\"a\"]}"),
            ("POST _security/user/bob/_password\n{ \"password\" : \"hun\\\"ter2\" }", "POST _security/user/bob/_password\n{ \"password\" : \"***\" }"),
            ("PUT _plugins/_security/api/internalusers/bob {\"hash\":\"$2y$12$abc\",\"password\":\"x\"}", "PUT _plugins/_security/api/internalusers/bob {\"hash\":\"***\",\"password\":\"***\"}"),
            ("PUT _plugins/_security/api/account {\"current_password\":\"a\",\"password\":\"b\"}", "PUT _plugins/_security/api/account {\"current_password\":\"***\",\"password\":\"***\"}"),
            ("PUT _security/user/bob {\"password_hash\":\"$2a$10$x\"}", "PUT _security/user/bob {\"password_hash\":\"***\"}"),
            ("PUT _snapshot/r {\"settings\":{\"api_key\":\"k\",\"bucket\":\"b\"}}", "PUT _snapshot/r {\"settings\":{\"api_key\":\"***\",\"bucket\":\"b\"}}"),
            // A key written with an escape is the same key.
            ("PUT _security/user/bob {\"pass\\u0077ord\":\"hunter2\"}", "PUT _security/user/bob {\"pass\\u0077ord\":\"***\"}"),
            ("POST _bulk\n{\"index\":{}}\n{\"password\":\"x\"}", "POST _bulk\n{\"index\":{}}\n{\"password\":\"***\"}"),
        ] {
            assert_eq!(masked(statement), expected);
        }
        // A comment before the request, a method in lower case, a value that is no JSON string or that never closes, a quote missing
        // before the name, a token, and a password in an array: none keeps its secret.
        for (statement, expected) in [
            ("# new user\nPUT _plugins/_security/api/internalusers/bob {\"hash\":\"$2y$hunter2\"}", "# new user\nPUT _plugins/_security/api/internalusers/bob {\"hash\":\"***\"}"),
            ("put _security/user/bob {\"password\":\"hunter2\"}", "put _security/user/bob {\"password\":\"***\"}"),
            ("PUT _security/user/bob {\"password\":\"hunter2", "PUT _security/user/bob {\"password\":\"***"),
            ("PUT _security/user/bob {\"roles\":[\"a],\"password\":\"hunter2\"}", "PUT _security/user/bob {\"roles\":[\"a],\"password\":\"***\"}"),
            ("POST _security/oauth2/token {\"grant_type\":\"refresh_token\",\"refresh_token\":\"hunter2\"}", "POST _security/oauth2/token {\"grant_type\":\"refresh_token\",\"refresh_token\":\"***\"}"),
            ("PUT _plugins/_security/api/internalusers/bob?pretty\n{\"password\":[\"hunter2\",\"two\"]}", "PUT _plugins/_security/api/internalusers/bob?pretty\n{\"password\":[\"***\",\"***\"]}"),
            ("PUT _security/user/bob {\"password\":\n\"hun\\\"ter2\"}", "PUT _security/user/bob {\"password\":\n\"***\"}"),
        ] {
            assert_eq!(masked(statement), expected);
        }
        // A request that has none, a `hash` outside the security plugin, a value that is no string, a value that is a key's name,
        // and text that is no console request stay.
        for statement in [
            "GET idx/_search {\"query\":{\"term\":{\"user\":\"password\"}}}",
            "POST idx/_doc {\"hash\":\"abc\"}",
            "POST idx/_doc {\"password\":null}",
            "SELECT '{\"password\":\"x\"}'",
            "db.t.insertOne({\"password\": \"x\"})",
        ] {
            assert_eq!(masked(statement), statement);
        }
    }
}
