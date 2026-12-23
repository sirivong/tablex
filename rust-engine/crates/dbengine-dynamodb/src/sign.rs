//! AWS Signature Version 4, for one request (<https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_sigv.html>).

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

pub(crate) struct Request<'a> {
    pub method: &'a str,
    /// The encoded path, `/` for DynamoDB.
    pub path: &'a str,
    /// The canonical (sorted, encoded) query string.
    pub query: &'a str,
    /// Every signed header: lower-case names in order.
    pub headers: &'a [(&'a str, &'a str)],
    pub body: &'a [u8],
    /// `20150830T123600Z`.
    pub date: &'a str,
    pub region: &'a str,
    pub service: &'a str,
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn hmac(key: &[u8], data: &str) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().into()
}

/// The key the string to sign is signed with: the secret, narrowed to a day, a region and a service.
fn signing_key(secret: &str, day: &str, region: &str, service: &str) -> [u8; 32] {
    let key = hmac(format!("AWS4{secret}").as_bytes(), day);
    let key = hmac(&key, region);
    let key = hmac(&key, service);
    hmac(&key, "aws4_request")
}

/// The value of the `Authorization` header.
pub(crate) fn authorization(request: &Request<'_>, access_key: &str, secret_key: &str) -> String {
    let mut headers = String::new();
    let mut signed = String::new();
    for (name, value) in request.headers {
        let _ = writeln!(headers, "{name}:{}", value.trim());
        if !signed.is_empty() {
            signed.push(';');
        }
        signed.push_str(name);
    }
    let canonical = format!(
        "{}\n{}\n{}\n{headers}\n{signed}\n{}",
        request.method,
        request.path,
        request.query,
        hex(&Sha256::digest(request.body))
    );
    let day = request.date.get(..8).unwrap_or(request.date);
    let scope = format!("{day}/{}/{}/aws4_request", request.region, request.service);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{scope}\n{}",
        request.date,
        hex(&Sha256::digest(canonical.as_bytes()))
    );
    let signature = hex(&hmac(
        &signing_key(secret_key, day, request.region, request.service),
        &to_sign,
    ));
    format!("AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed}, Signature={signature}")
}

#[cfg(test)]
mod tests {
    //! AWS's published examples: the key derivation and the IAM `ListUsers` request of the signing guide, and
    //! requests of the Signature Version 4 test suite.

    use super::*;

    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";

    #[test]
    fn the_signing_key_of_the_guide() {
        assert_eq!(
            hex(&signing_key(SECRET, "20120215", "us-east-1", "iam")),
            "f4780e2d9f65fa895f9c67b32ce1baf0b0d8a43505a000a1a9e090d414db404d"
        );
    }

    fn signature(method: &str, query: &str, headers: &[(&str, &str)], body: &str, service: &str) -> String {
        let value = authorization(
            &Request { method, path: "/", query, headers, body: body.as_bytes(), date: "20150830T123600Z", region: "us-east-1", service },
            "AKIDEXAMPLE",
            SECRET,
        );
        let signed: Vec<&str> = headers.iter().map(|(name, _)| *name).collect();
        let head = format!(
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/{service}/aws4_request, SignedHeaders={}, Signature=",
            signed.join(";")
        );
        value.strip_prefix(&head).unwrap_or_else(|| panic!("{value}")).to_owned()
    }

    #[test]
    fn the_list_users_request_of_the_guide() {
        let headers = [
            ("content-type", "application/x-www-form-urlencoded; charset=utf-8"),
            ("host", "iam.amazonaws.com"),
            ("x-amz-date", "20150830T123600Z"),
        ];
        assert_eq!(
            signature("GET", "Action=ListUsers&Version=2010-05-08", &headers, "", "iam"),
            "5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
        );
    }

    #[test]
    fn requests_of_the_test_suite() {
        let plain = [("host", "example.amazonaws.com"), ("x-amz-date", "20150830T123600Z")];
        // get-vanilla and post-vanilla.
        assert_eq!(
            signature("GET", "", &plain, "", "service"),
            "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
        assert_eq!(
            signature("POST", "", &plain, "", "service"),
            "5da7c1a2acd57cee7505fc6676e4e544621c30862966e37dddb68e92efbe5d6b"
        );
        // post-x-www-form-urlencoded: a signed body and content type.
        let form = [
            ("content-type", "application/x-www-form-urlencoded"),
            ("host", "example.amazonaws.com"),
            ("x-amz-date", "20150830T123600Z"),
        ];
        assert_eq!(
            signature("POST", "", &form, "Param1=value1", "service"),
            "ff11897932ad3f4e8b18135d722051e5ac45fc38421b1da7b9d196a0fe09473a"
        );
    }
}
