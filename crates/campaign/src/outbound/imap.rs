//! Reads replies to campaign email from an identity's own mailbox: a
//! minimal, read-only IMAP client over tokio-rustls (implicit TLS on 993).
//!
//! It logs in, EXAMINEs the INBOX (read-only, so nothing is marked seen),
//! searches recent messages and fetches only the headers that tie a message
//! to a campaign send: From, In-Reply-To, References, Subject and Date. The
//! host passes the same public-address check as SMTP.

use super::smtp::resolve_public;
use crate::domain::models::{DeliveryError, InboundReply};
use chrono::{DateTime, Utc};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::ServerName;

/// One network step.
const STEP: Duration = Duration::from_secs(30);
/// Longest response line accepted.
const MAX_LINE: usize = 16 * 1024;
/// Largest header literal accepted.
const MAX_LITERAL: usize = 64 * 1024;
/// Newest messages read per pass.
const MAX_MESSAGES: usize = 300;

/// Where and how to log in.
pub struct ImapLogin<'a> {
    /// IMAP host.
    pub host: &'a str,
    /// IMAP port; implicit TLS.
    pub port: u16,
    /// Login.
    pub username: &'a str,
    /// Password or app password.
    pub password: &'a str,
}

/// Reads mailboxes. Cheap to clone.
#[derive(Clone)]
pub struct ImapReader {
    tls: TlsConnector,
}

impl Default for ImapReader {
    fn default() -> Self {
        Self::new()
    }
}

type Stream = BufReader<TlsStream<TcpStream>>;

impl ImapReader {
    /// Verify servers against the Mozilla roots.
    pub fn new() -> Self {
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder_with_provider(
            rustls::crypto::aws_lc_rs::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
        Self {
            tls: TlsConnector::from(Arc::new(config)),
        }
    }

    /// Log in and out: the login works.
    pub async fn verify(&self, login: &ImapLogin<'_>) -> Result<(), DeliveryError> {
        let mut session = self.open(login).await?;
        let _ = session.command("LOGOUT").await;
        Ok(())
    }

    /// Headers of INBOX messages received since `since`, newest last.
    pub async fn recent(
        &self,
        login: &ImapLogin<'_>,
        since: DateTime<Utc>,
    ) -> Result<Vec<InboundReply>, DeliveryError> {
        let mut session = self.open(login).await?;
        session.command("EXAMINE INBOX").await?;
        let found = session
            .command(&format!("UID SEARCH SINCE {}", since.format("%d-%b-%Y")))
            .await?;
        let mut uids: Vec<u64> = found
            .lines
            .iter()
            .filter_map(|line| line.strip_prefix("* SEARCH"))
            .flat_map(|rest| rest.split_whitespace().filter_map(|uid| uid.parse().ok()))
            .collect();
        uids.sort_unstable();
        if uids.len() > MAX_MESSAGES {
            uids.drain(..uids.len() - MAX_MESSAGES);
        }
        let mut replies = Vec::new();
        if !uids.is_empty() {
            let set = uids
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let fetched = session
                .command(&format!(
                    "UID FETCH {set} (UID BODY.PEEK[HEADER.FIELDS (FROM IN-REPLY-TO REFERENCES SUBJECT DATE)])"
                ))
                .await?;
            for (line, literal) in fetched.literals {
                let Some(uid) = fetch_uid(&line) else { continue };
                if let Some(reply) = parse_headers(uid, &literal) {
                    replies.push(reply);
                }
            }
        }
        let _ = session.command("LOGOUT").await;
        Ok(replies)
    }

    async fn open(&self, login: &ImapLogin<'_>) -> Result<Session, DeliveryError> {
        let address = resolve_public(login.host, login.port).await?;
        let tcp = step(TcpStream::connect(address))
            .await?
            .map_err(|err| DeliveryError::Transient(format!("IMAP connection failed: {err}")))?;
        let name = ServerName::try_from(login.host.to_string())
            .map_err(|_| DeliveryError::Rejected("IMAP host is not a valid name".into()))?;
        let tls = step(self.tls.connect(name, tcp))
            .await?
            .map_err(|err| DeliveryError::Rejected(format!("IMAP TLS handshake failed: {err}")))?;
        let mut session = Session {
            stream: BufReader::new(tls),
            tag: 0,
        };
        let greeting = session.line().await?;
        if !greeting.starts_with("* OK") && !greeting.starts_with("* PREAUTH") {
            return Err(DeliveryError::Rejected(format!(
                "IMAP server refused the connection: {}",
                clip(&greeting)
            )));
        }
        let command = format!(
            "LOGIN {} {}",
            quote(login.username),
            quote(login.password)
        );
        match session.command(&command).await {
            Ok(_) => Ok(session),
            Err(DeliveryError::Rejected(_)) => Err(DeliveryError::Rejected(
                "IMAP login refused: check the username and app password".into(),
            )),
            Err(other) => Err(other),
        }
    }
}

/// A command's untagged lines and any literals, each with the line that
/// announced it.
struct Response {
    lines: Vec<String>,
    literals: Vec<(String, Vec<u8>)>,
}

struct Session {
    stream: Stream,
    tag: u32,
}

impl Session {
    async fn line(&mut self) -> Result<String, DeliveryError> {
        let mut line = Vec::new();
        let read = timeout(
            STEP,
            (&mut self.stream)
                .take(MAX_LINE as u64)
                .read_until(b'\n', &mut line),
        )
        .await
        .map_err(|_| DeliveryError::Transient("IMAP server timed out".into()))?
        .map_err(|err| DeliveryError::Transient(format!("IMAP connection failed: {err}")))?;
        if read == 0 {
            return Err(DeliveryError::Transient("IMAP connection closed".into()));
        }
        Ok(String::from_utf8_lossy(&line).trim_end().to_string())
    }

    async fn command(&mut self, command: &str) -> Result<Response, DeliveryError> {
        self.tag += 1;
        let tag = format!("m{}", self.tag);
        let wire = zeroize::Zeroizing::new(format!("{tag} {command}\r\n"));
        timeout(STEP, async {
            let stream = self.stream.get_mut();
            stream.write_all(wire.as_bytes()).await?;
            stream.flush().await
        })
        .await
        .map_err(|_| DeliveryError::Transient("IMAP server timed out".into()))?
        .map_err(|err| DeliveryError::Transient(format!("IMAP connection failed: {err}")))?;
        let mut response = Response {
            lines: Vec::new(),
            literals: Vec::new(),
        };
        loop {
            let line = self.line().await?;
            if let Some(rest) = line.strip_prefix(&format!("{tag} ")) {
                return if rest.starts_with("OK") {
                    Ok(response)
                } else {
                    Err(DeliveryError::Rejected(format!("IMAP {}", clip(rest))))
                };
            }
            if let Some(size) = literal_size(&line) {
                if size > MAX_LITERAL {
                    return Err(DeliveryError::Transient("IMAP literal too large".into()));
                }
                let mut literal = vec![0u8; size];
                timeout(STEP, self.stream.read_exact(&mut literal))
                    .await
                    .map_err(|_| DeliveryError::Transient("IMAP server timed out".into()))?
                    .map_err(|err| {
                        DeliveryError::Transient(format!("IMAP connection failed: {err}"))
                    })?;
                response.literals.push((line, literal));
            } else {
                response.lines.push(line);
            }
        }
    }
}

async fn step<F: Future>(future: F) -> Result<F::Output, DeliveryError> {
    timeout(STEP, future)
        .await
        .map_err(|_| DeliveryError::Transient("IMAP server timed out".into()))
}

/// An IMAP quoted string.
fn quote(value: &str) -> String {
    let escaped: String = value
        .chars()
        .filter(|c| *c != '\r' && *c != '\n')
        .flat_map(|c| match c {
            '\\' | '"' => vec!['\\', c],
            c => vec![c],
        })
        .collect();
    format!("\"{escaped}\"")
}

/// `{123}` at the end of a line announces a literal of that many bytes.
fn literal_size(line: &str) -> Option<usize> {
    let open = line.rfind('{')?;
    line.strip_suffix('}')?.get(open + 1..)?.parse().ok()
}

/// The UID in a `* 12 FETCH (UID 345 BODY[...] {n}` line.
fn fetch_uid(line: &str) -> Option<u64> {
    let at = line.find("UID ")?;
    line[at + 4..]
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

fn clip(text: &str) -> String {
    text.chars().take(200).collect()
}

/// Message-IDs named in a header, with their angle brackets.
fn message_ids(value: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find('<') {
        let Some(end) = rest[start..].find('>') else { break };
        ids.push(rest[start..start + end + 1].to_string());
        rest = &rest[start + end + 1..];
    }
    ids
}

fn parse_headers(uid: u64, raw: &[u8]) -> Option<InboundReply> {
    let (headers, _) = mailparse::parse_headers(raw).ok()?;
    let get = |name: &str| {
        headers
            .iter()
            .find(|header| header.get_key().eq_ignore_ascii_case(name))
            .map(|header| header.get_value())
    };
    let from = get("From")?;
    let from_email = mailparse::addrparse(&from)
        .ok()
        .and_then(|list| {
            list.iter().find_map(|addr| match addr {
                mailparse::MailAddr::Single(single) => Some(single.addr.clone()),
                mailparse::MailAddr::Group(group) => group.addrs.first().map(|a| a.addr.clone()),
            })
        })?
        .to_lowercase();
    let mut references = message_ids(&get("In-Reply-To").unwrap_or_default());
    references.extend(message_ids(&get("References").unwrap_or_default()));
    let received_at = get("Date")
        .and_then(|date| mailparse::dateparse(&date).ok())
        .and_then(|secs| DateTime::from_timestamp(secs, 0));
    Some(InboundReply {
        uid,
        from_email,
        references,
        subject: get("Subject"),
        received_at,
    })
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn literals_uids_and_quotes() {
        assert_eq!(literal_size("* 3 FETCH (UID 77 BODY[HEADER.FIELDS (FROM)] {120}"), Some(120));
        assert_eq!(literal_size("* OK done"), None);
        assert_eq!(fetch_uid("* 3 FETCH (UID 77 BODY[HEADER.FIELDS (FROM)] {120}"), Some(77));
        assert_eq!(quote(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(quote("x\r\ny"), "\"xy\"");
    }

    #[test]
    fn reply_headers_are_read() {
        let raw = b"From: Game Guru <GameGuru306@Gmail.com>\r\nIn-Reply-To: <a@x.info>\r\nReferences: <root@x.info> <a@x.info>\r\nSubject: Re: Hello\r\nDate: Tue, 08 Dec 2026 21:47:36 +0000\r\n\r\n";
        let reply = parse_headers(9, raw).expect("parses");
        assert_eq!(reply.from_email, "gameguru306@gmail.com");
        assert_eq!(reply.references, vec!["<a@x.info>", "<root@x.info>", "<a@x.info>"]);
        assert_eq!(reply.subject.as_deref(), Some("Re: Hello"));
        assert!(reply.received_at.is_some());
    }
}
