use crate::{
    config::{Config, GmailTransport, secret},
    error::{Error, Result},
    hash, now,
    source::Mail,
    state::Job,
};
use base64::{
    Engine,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use reqwest::{Client, Method};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

pub const SCOPES: [&str; 3] = [
    "https://www.googleapis.com/auth/gmail.insert",
    "https://www.googleapis.com/auth/gmail.readonly",
    "https://www.googleapis.com/auth/gmail.labels",
];

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    pub scopes: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Message {
    pub id: String,
    pub seen: bool,
    /// Gmail system label from the server, never a message header.
    pub sent: bool,
    pub trash: bool,
    pub deleted: bool,
    pub spam: bool,
    /// Set by IMAP reconciliation when the saved delivery label is still missing.
    pub missing_label: bool,
    pub raw: Option<Vec<u8>>,
}

impl Message {
    pub(crate) fn matches_source(&self, source: &[u8]) -> bool {
        self.raw.as_deref().is_some_and(|raw| {
            matches_original(raw, source) || (self.sent && crate::gmail_sent::matches(raw, source))
        })
    }
    pub(crate) fn discarded(&self) -> bool {
        self.trash || self.deleted || self.spam
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OriginalLocation {
    Historical,
    SentInbox,
    SentTrash,
}

pub trait Destination {
    /// List Trash IDs, or search for a unique header match without overlooking other folders.
    async fn trash_ids(&mut self, message_id: Option<&str>) -> Result<HashSet<String>>;
    async fn trash_message(&mut self, id: &str) -> Result<Option<Message>> {
        Ok(self.get(id, true).await?.filter(|m| m.trash && m.id == id))
    }
    async fn identity(&mut self) -> Result<String>;
    async fn label(&mut self, name: &str) -> Result<String>;
    async fn insert(&mut self, mail: &Mail, label: Option<&str>) -> Result<String> {
        self.insert_with_intent(mail, label, || Ok(())).await
    }
    /// Persist the delivery intent immediately before the first possible message write.
    async fn insert_with_intent(
        &mut self,
        mail: &Mail,
        label: Option<&str>,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<String>;
    async fn get(&mut self, id: &str, raw: bool) -> Result<Option<Message>>;
    fn flag_batch_size(&self) -> usize {
        1
    }
    /// A missing key means confirmed absence. Never return a partial search as success.
    async fn flags(&mut self, ids: &[&str]) -> Result<HashMap<String, Message>> {
        let mut found = HashMap::new();
        for &id in ids {
            if let Some(message) = self.get(id, false).await? {
                if message.id != id {
                    return Err(Error("gmail-id-mismatch"));
                }
                found.insert(message.id.clone(), message);
            }
        }
        Ok(found)
    }
    async fn reconcile(&mut self, job: &Job, label: Option<&str>) -> Result<Vec<Message>>;
    async fn complete_copy_label(&mut self, _job: &Job, _label: &str) -> Result<()> {
        Err(Error("copy-label-unverified"))
    }
    /// Read-only lookup of an existing, unmarked historical message.
    async fn find_original(
        &mut self,
        _source: &[u8],
        _location: OriginalLocation,
    ) -> Result<Option<Message>> {
        Ok(None)
    }
    /// Recheck the reserved Gmail ID and original before applying its saved label.
    async fn label_original(
        &mut self,
        _id: &str,
        _source: &[u8],
        _label: Option<&str>,
        _sent_inbox: bool,
    ) -> Result<()> {
        Err(Error("original-link-unsupported"))
    }
}

pub enum Backend {
    Api(Gmail),
    Imap(crate::gmail_imap::GmailImap),
}

impl Backend {
    pub fn new(config: &Config) -> Result<Self> {
        match config.gmail_transport {
            GmailTransport::Api => Ok(Self::Api(Gmail::new(config)?)),
            GmailTransport::Imap => Ok(Self::Imap(crate::gmail_imap::GmailImap::new(config)?)),
        }
    }
}

impl Destination for Backend {
    async fn trash_ids(&mut self, message_id: Option<&str>) -> Result<HashSet<String>> {
        match self {
            Self::Api(g) => g.trash_ids(message_id).await,
            Self::Imap(g) => g.trash_ids(message_id).await,
        }
    }
    async fn trash_message(&mut self, id: &str) -> Result<Option<Message>> {
        match self {
            Self::Api(g) => g.trash_message(id).await,
            Self::Imap(g) => g.trash_message(id).await,
        }
    }
    async fn identity(&mut self) -> Result<String> {
        match self {
            Self::Api(g) => g.identity().await,
            Self::Imap(g) => g.identity().await,
        }
    }
    async fn label(&mut self, name: &str) -> Result<String> {
        match self {
            Self::Api(g) => g.label(name).await,
            Self::Imap(g) => g.label(name).await,
        }
    }
    async fn insert_with_intent(
        &mut self,
        mail: &Mail,
        label: Option<&str>,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<String> {
        match self {
            Self::Api(g) => g.insert_with_intent(mail, label, before_write).await,
            Self::Imap(g) => g.insert_with_intent(mail, label, before_write).await,
        }
    }
    async fn get(&mut self, id: &str, raw: bool) -> Result<Option<Message>> {
        match self {
            Self::Api(g) => g.get(id, raw).await,
            Self::Imap(g) => g.get(id, raw).await,
        }
    }
    fn flag_batch_size(&self) -> usize {
        match self {
            Self::Api(g) => g.flag_batch_size(),
            Self::Imap(g) => g.flag_batch_size(),
        }
    }
    async fn flags(&mut self, ids: &[&str]) -> Result<HashMap<String, Message>> {
        match self {
            Self::Api(g) => g.flags(ids).await,
            Self::Imap(g) => g.flags(ids).await,
        }
    }
    async fn reconcile(&mut self, job: &Job, label: Option<&str>) -> Result<Vec<Message>> {
        match self {
            Self::Api(g) => g.reconcile(job, label).await,
            Self::Imap(g) => g.reconcile(job, label).await,
        }
    }
    async fn find_original(
        &mut self,
        source: &[u8],
        location: OriginalLocation,
    ) -> Result<Option<Message>> {
        match self {
            Self::Api(g) => g.find_original(source, location).await,
            Self::Imap(g) => g.find_original(source, location).await,
        }
    }
    async fn complete_copy_label(&mut self, job: &Job, label: &str) -> Result<()> {
        match self {
            Self::Api(g) => g.complete_copy_label(job, label).await,
            Self::Imap(g) => g.complete_copy_label(job, label).await,
        }
    }
    async fn label_original(
        &mut self,
        id: &str,
        source: &[u8],
        label: Option<&str>,
        sent_inbox: bool,
    ) -> Result<()> {
        match self {
            Self::Api(g) => g.label_original(id, source, label, sent_inbox).await,
            Self::Imap(g) => g.label_original(id, source, label, sent_inbox).await,
        }
    }
}

fn has_reserved_header(raw: &[u8]) -> bool {
    let field = b"X-PostNaru-Operation:";
    raw.split(|b| *b == b'\n')
        .take_while(|line| !line.is_empty() && *line != b"\r")
        .any(|line| {
            line.get(..field.len())
                .is_some_and(|name| name.eq_ignore_ascii_case(field))
        })
}

pub fn marked(raw: &[u8], operation: &str) -> Result<Vec<u8>> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or(Error("non-crlf-mime"))?;
    if has_reserved_header(&raw[..end]) {
        return Err(Error("reserved-header-present"));
    }
    let mut result = format!("X-PostNaru-Operation: {operation}\r\n").into_bytes();
    result.extend_from_slice(raw);
    Ok(result)
}

pub fn owned(raw: &[u8], operation: &str, digest: &str) -> bool {
    let marker = format!("X-PostNaru-Operation: {operation}\r\n");
    let Some(headers_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let positions: Vec<_> = raw
        .windows(marker.len())
        .enumerate()
        .filter_map(|(i, w)| {
            (w == marker.as_bytes()
                && i <= headers_end
                && (i == 0 || (i >= 2 && &raw[i - 2..i] == b"\r\n")))
                .then_some(i)
        })
        .collect();
    positions.len() == 1 && hash(&raw[positions[0] + marker.len()..]) == digest
}

pub(crate) fn has_operation(raw: &[u8], operation: &str) -> bool {
    let field = b"X-PostNaru-Operation:";
    raw.split(|b| *b == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .take_while(|line| !line.is_empty())
        .any(|line| {
            line.split_at_checked(field.len())
                .is_some_and(|(name, value)| {
                    name.eq_ignore_ascii_case(field) && value.trim_ascii() == operation.as_bytes()
                })
        })
}

/// A single top-level Message-ID is a search key. It is never sufficient to bind a message.
pub(crate) fn original_message_id(raw: &[u8]) -> Option<&str> {
    let end = raw.windows(4).position(|part| part == b"\r\n\r\n")?;
    let mut value: Option<&[u8]> = None;
    let mut in_id = false;
    for line in raw[..end].split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.starts_with(b" ") || line.starts_with(b"\t") {
            if in_id && !line.trim_ascii().is_empty() {
                if value.is_some_and(|s| !s.is_empty()) {
                    return None;
                }
                value = Some(line.trim_ascii());
            }
        } else {
            let colon = line.iter().position(|b| *b == b':')?;
            in_id = line[..colon].eq_ignore_ascii_case(b"Message-ID");
            if in_id {
                if value.is_some() {
                    return None;
                }
                value = Some(line[colon + 1..].trim_ascii());
            }
        }
    }
    let id = std::str::from_utf8(value?).ok()?;
    let inner = id.strip_prefix('<')?.strip_suffix('>')?;
    let (local, domain) = inner.split_once('@')?;
    (id.len() <= 998
        && !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && inner
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'<' | b'>')))
    .then_some(id)
}

pub(crate) const MAX_TRACE_BYTES: usize = 64 * 1024;

pub(crate) const TRACE_FIELDS: &[&[u8]] = &[
    b"Delivered-To",
    b"Received",
    b"X-Received",
    b"Return-Path",
    b"Received-SPF",
    b"Authentication-Results",
    b"ARC-Seal",
    b"ARC-Message-Signature",
    b"ARC-Authentication-Results",
    b"X-Forwarded-Encrypted",
    b"X-Forwarded-To",
    b"X-Forwarded-For",
    b"X-Google-Smtp-Source",
];

/// Delivery headers and one prior PostNaru marker may precede the exact Naver bytes.
pub(crate) fn matches_original(gmail: &[u8], source: &[u8]) -> bool {
    let Some(prefix) = gmail.strip_suffix(source) else {
        return false;
    };
    if prefix.is_empty() {
        return true;
    }
    if prefix.len() > MAX_TRACE_BYTES || !prefix.ends_with(b"\r\n") {
        return false;
    }
    let mut saw_marker = false;
    prefix[..prefix.len() - 1]
        .split(|b| *b == b'\n')
        .enumerate()
        .all(|(i, line)| {
            let Some(line) = line.strip_suffix(b"\r") else {
                return false;
            };
            if saw_marker
                || line.is_empty()
                || line.iter().any(|b| b.is_ascii_control() && *b != b'\t')
            {
                return false;
            }
            if let Some(value) = line.strip_prefix(b"X-PostNaru-Operation: ") {
                // marked() puts a single UUID immediately before the untouched source.
                saw_marker = true;
                return value.len() == 36
                    && uuid::Uuid::try_parse_ascii(value).is_ok_and(|id| {
                        id.get_version_num() == 4 && id.get_variant() == uuid::Variant::RFC4122
                    })
                    && !has_reserved_header(source);
            }
            if matches!(line.first(), Some(b' ' | b'\t')) {
                return i > 0;
            }
            line.iter().position(|b| *b == b':').is_some_and(|n| {
                TRACE_FIELDS
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&line[..n]))
            })
        })
}

pub struct Gmail {
    client: Client,
    credentials: Credentials,
    token: String,
    expires: i64,
    base: String,
    token_url: String,
}

pub fn http_client() -> Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .user_agent("PostNaru/0.1")
        .build()
        .map_err(|_| Error("http-client"))
}

pub async fn response(mut r: reqwest::Response) -> Result<Value> {
    let status = r.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(part) = r.chunk().await.map_err(|_| Error("network"))? {
        if bytes.len() + part.len() > 40_000_000 {
            return Err(Error("response-too-large"));
        }
        bytes.extend_from_slice(&part);
    }
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        return Err(classify(status, &value));
    }
    if value.is_null() {
        return Err(Error("invalid-api-response"));
    }
    Ok(value)
}

pub fn classify(status: u16, value: &Value) -> Error {
    let reason = value
        .pointer("/error/errors/0/reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    match (status, reason) {
        (401, _) => Error("authentication"),
        (_, "storageQuotaExceeded") | (507, _) => Error("capacity"),
        (429, _)
        | (
            _,
            "rateLimitExceeded" | "userRateLimitExceeded" | "quotaExceeded" | "dailyLimitExceeded",
        ) => Error("rate-limit"),
        (403, _) => Error("permission"),
        (404, _) => Error("not-found"),
        (500..=599, _) => Error("provider-transient"),
        _ => Error("gmail-rejected"),
    }
}

impl Gmail {
    pub fn new(config: &Config) -> Result<Self> {
        let credentials: Credentials = serde_json::from_str(&secret(&config.gmail_oauth_file)?)
            .map_err(|_| Error("oauth-file-invalid"))?;
        if credentials.refresh_token.is_empty()
            || credentials.client_id.is_empty()
            || !SCOPES
                .iter()
                .all(|s| credentials.scopes.iter().any(|v| v == s))
        {
            return Err(Error("oauth-scopes-or-token-missing"));
        }
        Ok(Self {
            client: http_client()?,
            credentials,
            token: String::new(),
            expires: 0,
            base: "https://gmail.googleapis.com/gmail/v1/users/me".into(),
            token_url: "https://oauth2.googleapis.com/token".into(),
        })
    }
    async fn access_token(&mut self) -> Result<()> {
        if now() + 60 < self.expires {
            return Ok(());
        }
        let res = self
            .client
            .post(&self.token_url)
            .form(&[
                ("client_id", self.credentials.client_id.as_str()),
                ("client_secret", self.credentials.client_secret.as_str()),
                ("refresh_token", self.credentials.refresh_token.as_str()),
                ("grant_type", "refresh_token"),
            ])
            .send()
            .await
            .map_err(|_| Error("network"))?;
        if matches!(res.status().as_u16(), 400 | 401) {
            return Err(Error("authentication"));
        }
        let body = response(res).await?;
        self.token = body["access_token"]
            .as_str()
            .ok_or(Error("invalid-token-response"))?
            .into();
        self.expires = now() + body["expires_in"].as_i64().unwrap_or(300).clamp(1, 3600);
        Ok(())
    }
    async fn request(
        &mut self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<Value> {
        self.request_with_intent(method, path, query, body, || Ok(()))
            .await
    }
    async fn request_with_intent(
        &mut self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<Value> {
        self.access_token().await?;
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .query(query);
        if let Some(body) = body {
            request = request.json(&body);
        }
        before_write()?;
        let res = request.send().await.map_err(|_| Error("network"))?;
        if res.status().as_u16() == 401 {
            self.expires = 0;
        }
        response(res).await
    }
    fn message(value: Value) -> Result<Message> {
        let empty = Vec::new();
        let labels = match value.get("labelIds") {
            Some(v) => v.as_array().ok_or(Error("invalid-api-response"))?,
            None => &empty,
        };
        Ok(Message {
            id: value["id"]
                .as_str()
                .ok_or(Error("invalid-api-response"))?
                .into(),
            sent: labels.iter().any(|x| x == "SENT"),
            seen: !labels.iter().any(|x| x == "UNREAD"),
            trash: labels.iter().any(|x| x == "TRASH"),
            deleted: false,
            spam: labels.iter().any(|x| x == "SPAM"),
            missing_label: false,
            raw: value["raw"]
                .as_str()
                .map(|s| {
                    URL_SAFE_NO_PAD
                        .decode(s)
                        .or_else(|_| URL_SAFE.decode(s))
                        .map_err(|_| Error("invalid-api-response"))
                })
                .transpose()?,
        })
    }
}

impl Destination for Gmail {
    async fn trash_ids(&mut self, message_id: Option<&str>) -> Result<HashSet<String>> {
        let mut ids = HashSet::new();
        let mut pages = HashSet::new();
        let mut query = vec![
            ("includeSpamTrash", "true".into()),
            ("maxResults", "500".into()),
        ];
        if let Some(id) = message_id {
            query.push(("q", format!("rfc822msgid:{id}")));
        } else {
            query.push(("labelIds", "TRASH".into()));
        }
        loop {
            let list = self.request(Method::GET, "/messages", &query, None).await?;
            if let Some(messages) = list["messages"].as_array() {
                for item in messages {
                    ids.insert(
                        item["id"]
                            .as_str()
                            .ok_or(Error("invalid-api-response"))?
                            .to_owned(),
                    );
                }
            } else if list.get("messages").is_some()
                || list["resultSizeEstimate"].as_u64() != Some(0)
            {
                return Err(Error("invalid-api-response"));
            }
            let Some(token) = list.get("nextPageToken") else {
                return Ok(ids);
            };
            let next = token
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or(Error("invalid-api-pagination"))?;
            if !pages.insert(next.to_owned()) {
                return Err(Error("invalid-api-pagination"));
            }
            query.retain(|(key, _)| *key != "pageToken");
            query.push(("pageToken", next.to_owned()));
        }
    }
    async fn identity(&mut self) -> Result<String> {
        self.request(Method::GET, "/profile", &[], None).await?["emailAddress"]
            .as_str()
            .map(str::to_owned)
            .ok_or(Error("invalid-api-response"))
    }
    async fn label(&mut self, name: &str) -> Result<String> {
        let list = self.request(Method::GET, "/labels", &[], None).await?;
        let labels = list["labels"]
            .as_array()
            .ok_or(Error("invalid-api-response"))?;
        if let Some(label) = labels.iter().find(|l| l["name"] == name) {
            if label["type"] != "user" {
                return Err(Error("label-not-user-label"));
            }
            return label["id"]
                .as_str()
                .map(str::to_owned)
                .ok_or(Error("invalid-api-response"));
        }
        self.request(Method::POST,"/labels",&[],Some(json!({"name":name,"labelListVisibility":"labelShow","messageListVisibility":"show"}))).await?["id"]
            .as_str().map(str::to_owned).ok_or(Error("invalid-api-response"))
    }
    async fn insert_with_intent(
        &mut self,
        mail: &Mail,
        label: Option<&str>,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<String> {
        let mut labels = vec!["INBOX"];
        labels.extend(label);
        if !mail.seen {
            labels.push("UNREAD");
        }
        // The legacy API can use Gmail's receipt time or the sender's Date header only.
        self.request_with_intent(
            Method::POST,
            "/messages",
            &[("internalDateSource", "receivedTime".into())],
            Some(json!({"raw":URL_SAFE_NO_PAD.encode(&mail.raw),"labelIds":labels})),
            before_write,
        )
        .await?["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or(Error("invalid-api-response"))
    }
    async fn get(&mut self, id: &str, raw: bool) -> Result<Option<Message>> {
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error("invalid-message-id"));
        }
        match self
            .request(
                Method::GET,
                &format!("/messages/{id}"),
                &[("format", if raw { "raw" } else { "minimal" }.into())],
                None,
            )
            .await
        {
            Ok(value) => Self::message(value).map(Some),
            Err(Error("not-found")) => Ok(None),
            Err(e) => Err(e),
        }
    }
    async fn reconcile(&mut self, job: &Job, _: Option<&str>) -> Result<Vec<Message>> {
        let mut matches = Vec::new();
        let mut page = String::new();
        // receivedTime is set on insert; a generous overlap tolerates modest clock skew.
        // shortcut: at most 10,000 recovery candidates, add history-based recovery if exceeded.
        for _ in 0..20 {
            let list = self
                .request(
                    Method::GET,
                    "/messages",
                    &[
                        ("q", format!("after:{}", job.created.saturating_sub(86400))),
                        ("includeSpamTrash", "true".into()),
                        ("maxResults", "500".into()),
                        ("pageToken", page.clone()),
                    ],
                    None,
                )
                .await?;
            if let Some(messages) = list["messages"].as_array() {
                for m in messages {
                    let id = m["id"].as_str().ok_or(Error("invalid-api-response"))?;
                    let message = self
                        .get(id, true)
                        .await?
                        .ok_or(Error("reconciliation-incomplete"))?;
                    if message.id != id {
                        return Err(Error("gmail-id-mismatch"));
                    }
                    let raw = message
                        .raw
                        .as_deref()
                        .ok_or(Error("invalid-api-response"))?;
                    if has_operation(raw, &job.operation) {
                        if !owned(raw, &job.operation, &job.digest) {
                            return Err(Error("copy-content-unverified"));
                        }
                        matches.push(message);
                        if matches.len() > 1 {
                            return Ok(matches);
                        }
                    }
                }
            } else if list.get("messages").is_some()
                || list["resultSizeEstimate"].as_u64() != Some(0)
            {
                return Err(Error("invalid-api-response"));
            }
            if list.get("nextPageToken").is_some_and(|v| !v.is_string()) {
                return Err(Error("invalid-api-pagination"));
            }
            match list["nextPageToken"].as_str() {
                Some(next) if next != page => page = next.into(),
                Some(_) => return Err(Error("invalid-api-pagination")),
                None => return Ok(matches),
            }
        }
        Err(Error("reconciliation-too-large"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    #[test]
    fn a_previous_operation_identifies_only_an_intact_original() {
        let source = b"Message-ID: <one@example.invalid>\r\n\r\nbody\r\n";
        let old = "fba869ff-6039-482d-a5bc-bccf5a78f4b3";
        let previous = marked(source, old).unwrap();
        let with_trace = [b"Received: trace\r\n".as_slice(), &previous].concat();
        assert!(matches_original(&previous, source));
        assert!(matches_original(&with_trace, source));
        assert!(!owned(&previous, "current-job", &hash(source)));
        assert!(!matches_original(
            &previous,
            b"Message-ID: <one@example.invalid>\r\n\r\nedit\r\n"
        ));

        let marker = previous.strip_suffix(source.as_slice()).unwrap();
        for extra in [
            marker,
            b"\tcontinued\r\n",
            b"\r\n",
            b"Subject: forwarded\r\n",
        ] {
            assert!(!matches_original(&[marker, extra, source].concat(), source));
        }
        assert!(!matches_original(&[marker, &previous].concat(), &previous));
    }

    #[test]
    fn only_one_top_level_id_and_intact_original_below_delivery_headers_can_link() {
        let original = b"mESsAgE-ID:\r\n <one@example.invalid>\r\nSubject: test\r\n\r\nbytes\r\n";
        assert_eq!(original_message_id(original), Some("<one@example.invalid>"));
        for invalid in [
            b"Subject: test\r\n\r\nMessage-ID: <one@test>\r\n".as_slice(),
            b"Message-ID: <one@test>\r\nMessage-ID: <one@test>\r\n\r\n",
            b"Message-ID: <one@test>\r\n second\r\n\r\n",
            b"Message-ID: <one@test> OR ALL\r\n\r\n",
            b"Message-ID: <one>\r\n\r\n",
        ] {
            assert!(original_message_id(invalid).is_none());
        }
        assert!(matches_original(original, original));
        for (prefix, allowed) in [
            (b"Delivered-To: bridge@example.invalid\r\nReceived: trace\r\n\tcontinued\r\nX-Forwarded-Encrypted: trace\r\nX-Received: trace\r\n".as_slice(), true),
            (b"Subject: forwarded\r\n\r\n", false),
            (b"Received: trace\r\n\r\n", false),
            (b"Received: trace\n", false),
            (b" received continuation\r\n", false),
            (b"Subject: changed\r\n", false),
            (b"Content-Type: message/rfc822\r\n", false),
            (b"Message-ID: <another@test>\r\n", false),
            (b"X-PostNaru-Operation: another-job\r\n", false),
        ] {
            assert_eq!(matches_original(&[prefix, original].concat(), original), allowed);
        }
        assert!(!matches_original(
            &[original.as_slice(), b"!"].concat(),
            original
        ));
    }

    struct Request {
        line: String,
        body: Vec<u8>,
        auth: bool,
    }
    async fn server(
        replies: Vec<Option<(u16, Value)>>,
    ) -> (Gmail, tokio::task::JoinHandle<Vec<Request>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for reply in replies {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let mut size = 0;
                let mut auth = false;
                loop {
                    let mut header = String::new();
                    stream.read_line(&mut header).await.unwrap();
                    if header == "\r\n" {
                        break;
                    }
                    if let Some(value) = header.to_lowercase().strip_prefix("content-length:") {
                        size = value.trim().parse().unwrap();
                    }
                    if header
                        .to_lowercase()
                        .starts_with("authorization: bearer synthetic-access")
                    {
                        auth = true;
                    }
                }
                let mut body = vec![0; size];
                stream.read_exact(&mut body).await.unwrap();
                requests.push(Request { line, body, auth });
                if let Some((status, body)) = reply {
                    let body = serde_json::to_vec(&body).unwrap();
                    stream.get_mut().write_all(format!("HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).as_bytes()).await.unwrap();
                    stream.get_mut().write_all(&body).await.unwrap();
                }
            }
            requests
        });
        (
            Gmail {
                client: http_client().unwrap(),
                credentials: Credentials {
                    client_id: "synthetic-client".into(),
                    client_secret: "synthetic-secret".into(),
                    refresh_token: "synthetic-refresh".into(),
                    scopes: SCOPES.iter().map(|s| s.to_string()).collect(),
                },
                token: String::new(),
                expires: 0,
                base: format!("http://{address}"),
                token_url: format!("http://{address}/token"),
            },
            task,
        )
    }
    fn ok(value: Value) -> Option<(u16, Value)> {
        Some((200, value))
    }
    fn token() -> Option<(u16, Value)> {
        ok(json!({"access_token":"synthetic-access","expires_in":3600}))
    }
    fn mail(raw: &[u8], seen: bool) -> Mail {
        Mail {
            raw: raw.to_vec(),
            seen,
            internal_date: 1_800_000_000,
        }
    }

    #[test]
    fn raw_accepts_padded_and_unpadded_base64url_but_rejects_invalid_encoding() {
        for raw in [b"a".as_slice(), b"ab", b"abc", b"\xfb\xff"] {
            for encoded in [URL_SAFE.encode(raw), URL_SAFE_NO_PAD.encode(raw)] {
                let message = Gmail::message(json!({"id":"synthetic","raw":encoded})).unwrap();
                assert_eq!(message.raw.as_deref(), Some(raw));
            }
        }
        for invalid in ["YQ===", "YQ=", "YR==", "Y!", "+/8="] {
            assert_eq!(
                Gmail::message(json!({"id":"synthetic","raw":invalid})).err(),
                Some(Error("invalid-api-response"))
            );
        }
    }

    #[tokio::test]
    async fn real_http_client_refreshes_inserts_and_uses_message_ids_only() {
        let raw = marked(
            include_bytes!("../tests/fixtures/korean-multipart.eml"),
            "operation",
        )
        .unwrap();
        let (mut gmail,task)=server(vec![token(),ok(json!({"emailAddress":"synthetic@gmail.com"})),
            ok(json!({"labels":[]})),ok(json!({"id":"Label_1"})),ok(json!({"id":"abc"})),
            ok(json!({"id":"abc","threadId":"same-thread","labelIds":["INBOX","UNREAD","Label_1"],"raw":URL_SAFE.encode(&raw)})),
            ok(json!({"id":"abc","threadId":"same-thread"})),
            ok(json!({"id":"def","threadId":"same-thread","labelIds":["UNREAD","STARRED"]}))]).await;
        assert_eq!(gmail.identity().await.unwrap(), "synthetic@gmail.com");
        let label = gmail.label("PostNaru").await.unwrap();
        assert_eq!(
            gmail
                .insert(&mail(&raw, false), Some(&label))
                .await
                .unwrap(),
            "abc"
        );
        assert_eq!(
            gmail.get("abc", true).await.unwrap().unwrap().raw,
            Some(raw.clone())
        );
        assert!(gmail.get("abc", false).await.unwrap().unwrap().seen);
        assert!(!gmail.get("def", false).await.unwrap().unwrap().seen);
        let requests = task.await.unwrap();
        assert!(requests[0].line.starts_with("POST /token "));
        assert!(String::from_utf8_lossy(&requests[0].body).contains("grant_type=refresh_token"));
        assert!(requests[1..].iter().all(|r| r.auth));
        assert!(
            requests[4]
                .line
                .starts_with("POST /messages?internalDateSource=receivedTime ")
        );
        let body: Value = serde_json::from_slice(&requests[4].body).unwrap();
        assert_eq!(body["labelIds"], json!(["INBOX", "Label_1", "UNREAD"]));
        assert!(body.get("threadId").is_none());
        assert_eq!(
            URL_SAFE_NO_PAD
                .decode(body["raw"].as_str().unwrap())
                .unwrap(),
            raw
        );
        assert!(
            requests[5]
                .line
                .starts_with("GET /messages/abc?format=raw ")
        );
        assert!(
            requests[6]
                .line
                .starts_with("GET /messages/abc?format=minimal ")
        );
    }

    #[tokio::test]
    async fn insert_without_a_custom_label_preserves_inbox_and_seen() {
        let (mut gmail, task) = server(vec![
            token(),
            ok(json!({"id":"read"})),
            ok(json!({"id":"unread"})),
        ])
        .await;
        assert_eq!(
            gmail.insert(&mail(b"synthetic", true), None).await.unwrap(),
            "read"
        );
        assert_eq!(
            gmail
                .insert(&mail(b"synthetic", false), None)
                .await
                .unwrap(),
            "unread"
        );
        let requests = task.await.unwrap();
        for (request, labels) in requests[1..]
            .iter()
            .zip([json!(["INBOX"]), json!(["INBOX", "UNREAD"])])
        {
            assert!(request.line.starts_with("POST /messages?"));
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["labelIds"], labels);
        }
    }

    #[tokio::test]
    async fn recovery_pages_include_trash_and_require_owned_content() {
        let source = include_bytes!("../tests/fixtures/korean-multipart.eml");
        let raw = marked(source, "operation").unwrap();
        let (mut gmail, task) = server(vec![
            token(),
            ok(json!({"messages":[{"id":"old"}],"nextPageToken":"page2"})),
            ok(json!({"id":"old","labelIds":[],"raw":URL_SAFE_NO_PAD.encode(source)})),
            ok(json!({"messages":[{"id":"ours"}]})),
            ok(json!({"id":"ours","labelIds":["TRASH"],"raw":URL_SAFE.encode(raw)})),
        ])
        .await;
        let job = Job {
            id: 1,
            folder: "INBOX".into(),
            epoch: 1,
            uid: 1,
            operation: "operation".into(),
            stage: "in_flight".into(),
            digest: hash(source),
            internal_date: Some(1_800_000_000),
            initial_seen: false,
            gmail_id: None,
            last_seen: false,
            created: 1_800_000_000,
            attempts: 0,
        };
        let result = gmail.reconcile(&job, Some("PostNaru")).await.unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "ours");
        let requests = task.await.unwrap();
        assert!(requests[1].line.contains("includeSpamTrash=true"));
        assert!(requests[3].line.contains("pageToken=page2"));
    }

    #[tokio::test]
    async fn trash_inventory_and_header_search_use_complete_read_only_api_queries() {
        let (mut gmail, task) = server(vec![
            token(),
            ok(json!({"messages":[{"id":"a"}],"nextPageToken":"next"})),
            ok(json!({"messages":[{"id":"b"}]})),
            ok(json!({"messages":[{"id":"a"},{"id":"other"}]})),
        ])
        .await;
        assert_eq!(
            gmail.trash_ids(None).await.unwrap(),
            HashSet::from(["a".into(), "b".into()])
        );
        assert_eq!(
            gmail
                .trash_ids(Some("<m@example.invalid>"))
                .await
                .unwrap()
                .len(),
            2
        );
        let requests = task.await.unwrap();
        assert!(
            requests[1..]
                .iter()
                .all(|r| r.line.starts_with("GET ") && r.line.contains("includeSpamTrash=true"))
        );
        assert!(
            requests[1].line.contains("labelIds=TRASH")
                && requests[2].line.contains("pageToken=next")
        );
        assert!(
            requests[3].line.contains("rfc822msgid") && !requests[3].line.contains("labelIds=")
        );
    }

    #[tokio::test]
    async fn missing_message_and_lost_post_response_are_not_retried() {
        let (mut gmail, task) = server(vec![token(), Some((404, json!({"error":{}}))), None]).await;
        assert!(gmail.get("abc", false).await.unwrap().is_none());
        assert_eq!(
            gmail
                .insert(&mail(b"synthetic", false), Some("label"))
                .await
                .err(),
            Some(Error("network"))
        );
        assert_eq!(task.await.unwrap().len(), 3);
    }

    #[test]
    fn errors_are_classified_without_provider_text() {
        for (status, reason, expected) in [
            (401, "", "authentication"),
            (403, "userRateLimitExceeded", "rate-limit"),
            (429, "", "rate-limit"),
            (403, "storageQuotaExceeded", "capacity"),
            (403, "forbidden", "permission"),
            (503, "", "provider-transient"),
        ] {
            let error = classify(
                status,
                &json!({"error":{"message":"PRIVATE SENTINEL","errors":[{"reason":reason}]}}),
            );
            assert_eq!(error.0, expected);
            assert!(!format!("{error:?} {error}").contains("PRIVATE"));
        }
    }

    #[test]
    fn marker_verification_preserves_bytes_and_rejects_forgery_or_rewrites() {
        let raw = include_bytes!("../tests/fixtures/korean-multipart.eml");
        let rendered = marked(raw, "abc").unwrap();
        let mut provider = b"Received: synthetic provider\r\n".to_vec();
        provider.extend_from_slice(&rendered);
        assert!(owned(&provider, "abc", &hash(raw)));
        assert!(!owned(&provider, "other", &hash(raw)));
        provider.push(b'!');
        assert!(!owned(&provider, "abc", &hash(raw)));
        assert_eq!(
            marked(&rendered, "next").err(),
            Some(Error("reserved-header-present"))
        );
        assert!(!owned(b"xX-PostNaru-Operation: abc\r\n\r\n", "abc", "none"));
        let body_marker = b"From: a@example.invalid\r\n\r\nX-PostNaru-Operation: abc\r\n";
        assert!(!owned(body_marker, "abc", "none"));
    }
}
