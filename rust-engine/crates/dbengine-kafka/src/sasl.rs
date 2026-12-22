//! SASL messages: PLAIN (RFC 4616) and SCRAM-SHA-256 / SCRAM-SHA-512 (RFC 5802, 7677), the three
//! mechanisms of the `sasl` URI parameter. The exchange itself (`SaslHandshake`, then
//! `SaslAuthenticate` rounds) is in `wire`.

use crate::config::Mechanism;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use engine_driver_kit::BackendError;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256, Sha512};

fn failed(message: impl Into<String>) -> BackendError {
    BackendError::with_code("connect.auth_failed", message)
}

/// `\0user\0password`.
pub(crate) fn plain(user: &str, password: &str) -> Vec<u8> {
    let mut message = Vec::with_capacity(user.len() + password.len() + 2);
    message.push(0);
    message.extend_from_slice(user.as_bytes());
    message.push(0);
    message.extend_from_slice(password.as_bytes());
    message
}

macro_rules! hash_functions {
    ($hmac:ident, $hash:ident, $pbkdf2:ident, $digest:ty) => {
        fn $hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
            let mut mac = <Hmac<$digest> as Mac>::new_from_slice(key).expect("HMAC takes any key length");
            mac.update(data);
            mac.finalize().into_bytes().to_vec()
        }

        fn $hash(data: &[u8]) -> Vec<u8> {
            <$digest>::digest(data).to_vec()
        }

        /// `Hi()` of RFC 5802: PBKDF2 with HMAC as the pseudo-random function, one block.
        fn $pbkdf2(password: &[u8], salt: &[u8], iterations: u32) -> Vec<u8> {
            let mut first = salt.to_vec();
            first.extend_from_slice(&1u32.to_be_bytes());
            let mut block = $hmac(password, &first);
            let mut result = block.clone();
            for _ in 1..iterations {
                block = $hmac(password, &block);
                for (byte, next) in result.iter_mut().zip(&block) {
                    *byte ^= next;
                }
            }
            result
        }
    };
}

hash_functions!(hmac256, hash256, hi256, Sha256);
hash_functions!(hmac512, hash512, hi512, Sha512);

/// The more iterations a server asks for, the longer the login takes: a server that asks for more
/// than this is refused instead of keeping the connection busy (Kafka's own limit is 16384).
const MAX_ITERATIONS: u32 = 1_000_000;
/// The fewest iterations a server may ask for (the same floor as Kafka's own client).
const MIN_ITERATIONS: u32 = 4096;

/// One SCRAM exchange of the client side.
pub(crate) struct Scram {
    sha512: bool,
    user: String,
    password: String,
    nonce: String,
    first_bare: String,
    /// `client-first-bare,server-first,client-final-without-proof`, once the server answered.
    auth_message: Option<String>,
    server_key_signature: Option<Vec<u8>>,
}

impl Scram {
    pub(crate) fn new(mechanism: Mechanism, user: &str, password: &str, nonce: String) -> Self {
        debug_assert!(mechanism != Mechanism::Plain);
        Self {
            sha512: mechanism == Mechanism::Scram512,
            user: user.to_owned(),
            password: password.to_owned(),
            first_bare: format!("n={},r={nonce}", user.replace('=', "=3D").replace(',', "=2C")),
            nonce,
            auth_message: None,
            server_key_signature: None,
        }
    }

    fn hmac(&self, key: &[u8], data: &[u8]) -> Vec<u8> {
        if self.sha512 { hmac512(key, data) } else { hmac256(key, data) }
    }

    fn hash(&self, data: &[u8]) -> Vec<u8> {
        if self.sha512 { hash512(data) } else { hash256(data) }
    }

    /// `client-first-message`.
    pub(crate) fn first(&self) -> Vec<u8> {
        format!("n,,{}", self.first_bare).into_bytes()
    }

    /// `client-final-message` for the server's first message.
    pub(crate) fn respond(&mut self, server_first: &[u8]) -> Result<Vec<u8>, BackendError> {
        let server_first = std::str::from_utf8(server_first).map_err(|_| failed("the SCRAM reply is not text"))?;
        if let Some(error) = server_first.strip_prefix("e=") {
            return Err(failed(format!("the broker refused the login: {error}")));
        }
        let (mut nonce, mut salt, mut iterations) = (None, None, None);
        for part in server_first.split(',') {
            match part.split_once('=') {
                Some(("r", value)) => nonce = Some(value),
                Some(("s", value)) => salt = Some(value),
                Some(("i", value)) => iterations = value.parse::<u32>().ok(),
                _ => {}
            }
        }
        let (Some(nonce), Some(salt), Some(iterations)) = (nonce, salt, iterations) else {
            return Err(failed("the SCRAM reply has no nonce, salt or iteration count"));
        };
        if !nonce.starts_with(&self.nonce) || nonce.len() == self.nonce.len() {
            return Err(failed("the SCRAM reply does not extend the client nonce"));
        }
        // The floor is Kafka's own client rule (4096): a lower count is a broker (or something in the way) that makes the salted
        // password cheap to guess.
        if !(MIN_ITERATIONS..=MAX_ITERATIONS).contains(&iterations) {
            return Err(failed(format!("the broker asks for {iterations} SCRAM iterations (this client takes {MIN_ITERATIONS} to {MAX_ITERATIONS})")));
        }
        let salt = B64.decode(salt).map_err(|_| failed("the SCRAM salt is not base64"))?;
        let salted = if self.sha512 {
            hi512(self.password.as_bytes(), &salt, iterations)
        } else {
            hi256(self.password.as_bytes(), &salt, iterations)
        };
        let final_without_proof = format!("c=biws,r={nonce}");
        let auth_message = format!("{},{server_first},{final_without_proof}", self.first_bare);
        let client_key = self.hmac(&salted, b"Client Key");
        let stored_key = self.hash(&client_key);
        let signature = self.hmac(&stored_key, auth_message.as_bytes());
        let proof: Vec<u8> = client_key.iter().zip(&signature).map(|(a, b)| a ^ b).collect();
        let server_key = self.hmac(&salted, b"Server Key");
        self.server_key_signature = Some(self.hmac(&server_key, auth_message.as_bytes()));
        self.auth_message = Some(auth_message);
        let _ = &self.user;
        Ok(format!("{final_without_proof},p={}", B64.encode(proof)).into_bytes())
    }

    /// Checks `server-final-message`: the broker knows the password too.
    pub(crate) fn verify(&self, server_final: &[u8]) -> Result<(), BackendError> {
        let text = std::str::from_utf8(server_final).map_err(|_| failed("the SCRAM reply is not text"))?;
        if let Some(error) = text.strip_prefix("e=") {
            return Err(failed(format!("the broker refused the login: {error}")));
        }
        let signature = text
            .strip_prefix("v=")
            .and_then(|value| B64.decode(value).ok())
            .ok_or_else(|| failed("the SCRAM reply has no server signature"))?;
        match &self.server_key_signature {
            Some(expected) if *expected == signature => Ok(()),
            _ => Err(failed("the broker's SCRAM signature is wrong: it does not know the password")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 7677 section 3.
    #[test]
    fn scram_sha_256_matches_the_rfc_7677_example() {
        let mut scram = Scram::new(Mechanism::Scram256, "user", "pencil", "rOprNGfwEbeRWgbNEkqO".into());
        assert_eq!(scram.first(), b"n,,n=user,r=rOprNGfwEbeRWgbNEkqO");
        let reply = scram
            .respond(b"r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096")
            .unwrap();
        assert_eq!(
            String::from_utf8(reply).unwrap(),
            "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
        );
        scram.verify(b"v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=").unwrap();
        assert!(scram.verify(b"v=AAAA").is_err());
        assert!(scram.verify(b"e=invalid-proof").is_err());
    }

    #[test]
    fn scram_sha_512_round_trips_with_a_server_that_knows_the_password() {
        // The server side of the same exchange, written from the RFC, with a different salt.
        let (user, password, salt, iterations) = ("a=b,c", "s3cret", b"saltsalt".to_vec(), 4096);
        let mut scram = Scram::new(Mechanism::Scram512, user, password, "clientnonce".into());
        assert_eq!(scram.first(), b"n,,n=a=3Db=2Cc,r=clientnonce");
        let server_first = format!("r=clientnonceSERVER,s={},i={iterations}", B64.encode(&salt));
        let reply = String::from_utf8(scram.respond(server_first.as_bytes()).unwrap()).unwrap();
        let (without_proof, proof) = reply.rsplit_once(",p=").unwrap();
        assert_eq!(without_proof, "c=biws,r=clientnonceSERVER");
        let salted = hi512(password.as_bytes(), &salt, iterations);
        let auth = format!("n=a=3Db=2Cc,r=clientnonce,{server_first},{without_proof}");
        let client_key = hmac512(&salted, b"Client Key");
        let expected: Vec<u8> = client_key
            .iter()
            .zip(hmac512(&hash512(&client_key), auth.as_bytes()))
            .map(|(a, b)| a ^ b)
            .collect();
        assert_eq!(proof, B64.encode(expected));
        let server_final = format!("v={}", B64.encode(hmac512(&hmac512(&salted, b"Server Key"), auth.as_bytes())));
        scram.verify(server_final.as_bytes()).unwrap();
    }

    #[test]
    fn a_reply_that_does_not_extend_the_nonce_or_asks_too_much_is_refused() {
        let mut scram = Scram::new(Mechanism::Scram256, "u", "p", "abc".into());
        assert!(scram.respond(b"r=xyz,s=c2FsdA==,i=4096").is_err());
        assert!(scram.respond(b"r=abc,s=c2FsdA==,i=4096").is_err());
        assert!(scram.respond(b"r=abcd,s=c2FsdA==,i=99999999").is_err());
        assert!(scram.respond(b"r=abcd,s=c2FsdA==,i=0").is_err());
        // Below Kafka's own floor of 4096, and the floor itself.
        let low = scram.respond(b"r=abcd,s=c2FsdA==,i=4095").unwrap_err();
        assert!(low.message.contains("4095") && low.message.contains("4096"), "{}", low.message);
        assert!(scram.respond(b"r=abcd,s=c2FsdA==,i=1").is_err());
        assert!(scram.respond(b"r=abcd,s=c2FsdA==,i=4096").is_ok());
        assert!(scram.respond(b"r=abcd,s=!!,i=4096").is_err());
        assert!(scram.respond(b"e=other-error").unwrap_err().message.contains("other-error"));
    }

    #[test]
    fn plain_is_nul_separated() {
        assert_eq!(plain("u", "pw"), b"\0u\0pw");
    }
}
