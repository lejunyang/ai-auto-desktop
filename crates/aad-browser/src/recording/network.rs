use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub fn sensitive(key: &str) -> bool {
    let key = key.to_ascii_lowercase().replace(['-', '_'], "");
    // Redirect destinations can nest encoded authorization challenges. Omit
    // the whole value rather than relying on a finite URL decoding depth.
    if matches!(
        key.as_str(),
        "code" | "returnto" | "returnurl" | "redirecturi" | "redirecturl" | "callback"
    ) {
        return true;
    }
    [
        "authorization",
        "cookie",
        "setcookie",
        "password",
        "passwd",
        "secret",
        "token",
        "ticket",
        "credential",
        "apikey",
        "otp",
        "verificationcode",
    ]
    .iter()
    .any(|part| key.contains(part))
}

/// Opt-in only. Unknown opaque bodies are omitted rather than claiming to be safe.
pub fn redact(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                // URL-bearing headers may contain relative destinations and
                // arbitrarily nested login challenges. Omit the entire value.
                if sensitive(key)
                    || key.eq_ignore_ascii_case("location")
                    || key.eq_ignore_ascii_case("referer")
                    || key == "postDataEntries"
                    || key == "urlFragment"
                {
                    *value = json!("[REDACTED]");
                } else if key == "url" || key == "documentURL" || key == "href" {
                    if let Some(text) = value.as_str() {
                        *value = json!(redact_url(text));
                    }
                } else if key == "postData"
                    || key == "body"
                    || key == "payloadData"
                    || key == "data" && value.is_string()
                {
                    if let Some(text) = value.as_str() {
                        if let Ok(mut parsed) = serde_json::from_str::<Value>(text) {
                            redact(&mut parsed);
                            *value = json!(parsed.to_string());
                        } else {
                            *value = json!("[REDACTED OPAQUE BODY]");
                        }
                    } else {
                        redact(value);
                    }
                } else {
                    redact(value);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact(item)
            }
        }
        _ => {}
    }
}

/// The address with credentials, fragment and sensitive query values removed.
pub fn redact_url(text: &str) -> String {
    let Ok(mut url) = url::Url::parse(text) else {
        return "[REDACTED URL]".into();
    };
    let pairs: Vec<_> = url
        .query_pairs()
        .map(|(k, v)| {
            (
                k.to_string(),
                if sensitive(&k) {
                    "[REDACTED]".into()
                } else {
                    v.to_string()
                },
            )
        })
        .collect();
    if url.query().is_some() {
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    url.set_fragment(None);
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.to_string()
}

pub fn truncate(text: &str, limit: usize) -> (&str, bool) {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], end < text.len())
}

pub fn route(text: &str) -> String {
    url::Url::parse(text)
        .map(|u| format!("{}{}", u.origin().ascii_serialization(), u.path()))
        .unwrap_or_else(|_| text.to_string())
}

pub fn important(kind: &str, status: u64, url: &str) -> bool {
    matches!(
        kind,
        "Document" | "XHR" | "Fetch" | "Other" | "WebSocket" | "EventSource"
    ) || status >= 400
        || url.to_ascii_lowercase().contains("qr")
}

/// A small reading aid; complete captured values remain in network evidence.
pub fn business_summary(body: &Value) -> Value {
    let parsed = body
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let Some(parsed) = parsed else {
        return Value::Null;
    };
    let mut result = serde_json::Map::new();
    for (prefix, value) in [("", &parsed), ("data.", &parsed["data"])] {
        if let Some(fields) = value.as_object() {
            for key in [
                "status",
                "state",
                "code",
                "message",
                "id",
                "qr_id",
                "expires_in",
                "order_id",
                "name",
            ] {
                if let Some(value) = fields.get(key) {
                    if value.is_string() || value.is_number() || value.is_boolean() {
                        let short = if let Some(s) = value.as_str() {
                            json!(truncate(s, 160).0)
                        } else {
                            value.clone()
                        };
                        result.insert(format!("{prefix}{key}"), short);
                    }
                }
            }
        }
    }
    Value::Object(result)
}

/// Fold only exact request/body/status repetitions. Different business states
/// (including two different HTTP 200 payloads) must remain separate evidence.
pub fn fingerprint(record: &Value) -> String {
    let mut headers = record["response"]["headers"].clone();
    if let Some(headers) = headers.as_object_mut() {
        headers.retain(|key, _| {
            !matches!(key.to_ascii_lowercase().as_str(), "date" | "server-timing")
        });
    }
    let semantic = json!([
        record["page_id"],
        record["session"],
        record["frame_id"],
        record["step_id"],
        // Two requests that look identical on the wire but were decided
        // differently are not the same evidence; folding them would make the
        // group head speak for another request's attribution.
        record["association"],
        record["attribution"]["confidence"],
        record["attribution"]["reasons"],
        record["request"],
        record["response"]["status"],
        headers,
        record["body"],
        record["error"],
        record["request_gate"]
    ]);
    format!("{:x}", Sha256::digest(semantic.to_string().as_bytes()))
}

/// A folded group keeps at most this many member references; the count keeps
/// growing so a truncated list is still visible.
pub const MAX_MEMBERS: usize = 128;
const POLL_MIN_SAMPLES: usize = 3;
const POLL_MIN_INTERVAL_MS: u64 = 100;
const POLL_MAX_INTERVAL_MS: u64 = 30_000;
const POLL_DEVIATION_PERCENT: u64 = 50;
const ENDPOINT_HISTORY: usize = 8;
const RELATED_WINDOW_MS: u64 = 30_000;

/// The result of linking a polling group to an earlier request. `related` is
/// "none", "inferred" or "ambiguous"; `candidates` lists the qualifying roots
/// when the evidence cannot pick one.
struct RootLink {
    root: Option<String>,
    related: &'static str,
    reason: Option<&'static str>,
    candidates: Vec<String>,
}
impl RootLink {
    fn none() -> Self {
        Self {
            root: None,
            related: "none",
            reason: None,
            candidates: Vec::new(),
        }
    }
    fn one(id: &str, reason: &'static str) -> Self {
        Self {
            root: Some(id.to_string()),
            related: "inferred",
            reason: Some(reason),
            candidates: Vec::new(),
        }
    }
    fn ambiguous(candidates: Vec<String>) -> Self {
        Self {
            root: None,
            related: "ambiguous",
            reason: Some("multiple_root_candidates"),
            candidates,
        }
    }
    /// A qualifying root without a verifiable link. The candidate stays
    /// visible, but the relation is not inferred from order alone.
    fn unverified(candidates: Vec<String>) -> Self {
        Self {
            root: None,
            related: "none",
            reason: Some("no_verifiable_link"),
            candidates,
        }
    }
}

/// The normalized name of an identity-like field. Transport and session
/// identifiers are excluded because they are shared by every request rather
/// than by one business operation. The name is kept with the value so a log
/// `id` cannot be mistaken for an order `order_id` that happens to be equal.
fn identity_key(key: &str) -> Option<String> {
    let key = key.to_ascii_lowercase().replace(['-', '_'], "");
    if matches!(
        key.as_str(),
        "requestid" | "traceid" | "spanid" | "sessionid" | "pageid" | "frameid" | "connectionid"
    ) {
        return None;
    }
    (key == "id" || key.ends_with("id") || key == "sku" || key.ends_with("no")).then_some(key)
}

/// Business identities are (field, value) pairs. Comparing values alone would
/// tie unrelated fields that happen to hold the same string.
type BusinessKeys = BTreeSet<(String, String)>;

fn collect_scalar(key: &str, value: &Value, out: &mut BusinessKeys) {
    match value {
        Value::String(text) if text.len() >= 3 => {
            out.insert((key.to_string(), text.clone()));
        }
        Value::Number(number) => {
            out.insert((key.to_string(), number.to_string()));
        }
        _ => {}
    }
}

/// Collect identity pairs from captured JSON. Opaque strings are ignored: a
/// match is only meaningful when both sides expose it as a named field.
fn collect_identity(value: &Value, out: &mut BusinessKeys) {
    match value {
        Value::String(text) => {
            if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                collect_identity(&parsed, out);
            }
        }
        Value::Object(map) => {
            for (key, value) in map {
                if let Some(key) = identity_key(key) {
                    collect_scalar(&key, value, out);
                }
                collect_identity(value, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_identity(item, out);
            }
        }
        _ => {}
    }
}

fn business_keys(record: &Value) -> BusinessKeys {
    let mut keys = BusinessKeys::new();
    if let Some(url) = record["request"]["url"].as_str() {
        if let Ok(url) = url::Url::parse(url) {
            for (key, value) in url.query_pairs() {
                if let Some(key) = identity_key(&key) {
                    if value.len() >= 3 {
                        keys.insert((key, value.into_owned()));
                    }
                }
            }
        }
    }
    collect_identity(&record["request"]["postData"], &mut keys);
    collect_identity(&record["body"], &mut keys);
    keys
}

#[derive(Default)]
pub struct Groups {
    pub records: BTreeMap<String, Value>,
    last: BTreeMap<String, String>,
    sequence: u64,
    pub bytes: usize,
    /// Recent request start times per endpoint identity, so a repeating
    /// periodic shape is visible without folding different business states.
    endpoint: BTreeMap<String, VecDeque<u64>>,
    /// Which folded groups belong to an endpoint, so every group of the same
    /// endpoint reports the same polling shape instead of the state seen when
    /// that group happened to be created.
    endpoint_groups: BTreeMap<String, Vec<String>>,
}
impl Groups {
    pub fn new() -> Self {
        Self {
            records: BTreeMap::new(),
            last: BTreeMap::new(),
            sequence: 0,
            bytes: 0,
            endpoint: BTreeMap::new(),
            endpoint_groups: BTreeMap::new(),
        }
    }

    /// The endpoint identity ignores query values and body so polling shape is
    /// measured per resource; the original URL and body stay in the evidence.
    fn endpoint_key(record: &Value) -> String {
        json!([
            record["page_id"],
            record["session"],
            record["frame_id"],
            record["step_id"],
            record["request"]["method"],
            route(record["request"]["url"].as_str().unwrap_or(""))
        ])
        .to_string()
    }

    /// Classify the shape of repeated requests to one endpoint. This describes
    /// polling form only; it never assigns the group to an action.
    fn polling(&mut self, key: &str, record: &Value) -> Value {
        if !self.endpoint.contains_key(key) && self.endpoint.len() >= 256 {
            // Bound the endpoint index; the oldest key is not needed for a new
            // classification and its records keep their own evidence.
            if let Some(oldest) = self.endpoint.keys().next().cloned() {
                self.endpoint.remove(&oldest);
                self.endpoint_groups.remove(&oldest);
            }
        }
        if let Some(started) = record["started_ms"].as_u64() {
            let history = self.endpoint.entry(key.to_string()).or_default();
            history.push_back(started);
            while history.len() > ENDPOINT_HISTORY {
                history.pop_front();
            }
        }
        let times: Vec<u64> = self
            .endpoint
            .get(key)
            .map(|h| h.iter().copied().collect())
            .unwrap_or_default();
        let group_ref = record["id"].clone();
        if times.len() < 2 {
            return json!({"state":"no","reasons":["single_sample"],"group_ref":group_ref,"root_request_ref":null,"related":"none"});
        }
        let intervals: Vec<u64> = times
            .windows(2)
            .map(|w| w[1].saturating_sub(w[0]))
            .collect();
        let mut sorted = intervals.clone();
        sorted.sort_unstable();
        let median = sorted[sorted.len() / 2];
        let in_range = intervals
            .iter()
            .all(|i| (POLL_MIN_INTERVAL_MS..=POLL_MAX_INTERVAL_MS).contains(i));
        let regular = in_range
            && median > 0
            && intervals.iter().all(|i| {
                let delta = i.abs_diff(median);
                delta * 100 <= median * POLL_DEVIATION_PERCENT
            });
        if times.len() >= POLL_MIN_SAMPLES && regular {
            json!({"state":"yes","reasons":["periodic_endpoint",format!("interval_ms:{median}")],"group_ref":group_ref,"root_request_ref":null,"related":"none"})
        } else if times.len() >= POLL_MIN_SAMPLES {
            json!({"state":"suspected","reasons":["irregular_interval"],"group_ref":group_ref,"root_request_ref":null,"related":"none"})
        } else {
            json!({"state":"suspected","reasons":["two_samples"],"group_ref":group_ref,"root_request_ref":null,"related":"none"})
        }
    }

    /// An earlier non-GET request on the same owner step and session is a
    /// passive link from a polling group to its trigger. A single candidate is
    /// inferred, never assigned. When several earlier requests qualify, order
    /// alone cannot say which one started the polling; only a verifiable
    /// business key shared with the polling request may pick one, otherwise the
    /// link stays ambiguous with no root.
    fn related_root(&self, record: &Value) -> RootLink {
        let step = record["step_id"].as_u64();
        let Some(started) = record["started_ms"].as_u64() else {
            return RootLink::none();
        };
        // A polling member may have no step of its own: a timer is never
        // assigned on its stack. Its root is then an assigned request in the
        // same session that precedes it. Without an assigned step the relation
        // can only be inferred from a shared business key, never from order.
        let candidates: Vec<&Value> = self
            .records
            .values()
            .filter(|other| {
                match step {
                    Some(step) => {
                        if other["step_id"].as_u64() != Some(step) {
                            return false;
                        }
                    }
                    None => {
                        if other["step_id"].as_u64().is_none() {
                            return false;
                        }
                    }
                }
                if other["session"] != record["session"] {
                    return false;
                }
                let method = other["request"]["method"].as_str().unwrap_or("");
                if method.eq_ignore_ascii_case("GET") {
                    return false;
                }
                other["started_ms"]
                    .as_u64()
                    .is_some_and(|s| s <= started && started - s <= RELATED_WINDOW_MS)
            })
            .collect();
        let ids: Vec<String> = candidates
            .iter()
            .filter_map(|other| other["id"].as_str().map(str::to_string))
            .collect();
        match candidates.as_slice() {
            [] => RootLink::none(),
            [only] => {
                let polling_keys = business_keys(record);
                match only["id"].as_str() {
                    Some(id) if !business_keys(only).is_disjoint(&polling_keys) => {
                        RootLink::one(id, "shared_business_key")
                    }
                    Some(id) if step.is_some() => RootLink::unverified(vec![id.to_string()]),
                    _ => RootLink::none(),
                }
            }
            _ => {
                let polling_keys = business_keys(record);
                let matching: Vec<&&Value> = candidates
                    .iter()
                    .filter(|other| !business_keys(other).is_disjoint(&polling_keys))
                    .collect();
                match matching.as_slice() {
                    [only] => match only["id"].as_str() {
                        Some(id) => RootLink::one(id, "shared_business_key"),
                        None => RootLink::ambiguous(ids),
                    },
                    // No business key can pick a root, or several share it.
                    _ if step.is_none() && matching.is_empty() => RootLink::none(),
                    _ => RootLink::ambiguous(ids),
                }
            }
        }
    }

    /// Give every group of an endpoint the same endpoint-level polling shape.
    /// The shape describes the repeated endpoint, so a group created before the
    /// third sample must not keep saying "two_samples" while a later group of
    /// the same endpoint says "yes".
    fn apply_polling(&mut self, endpoint: &str, polling: &Value) {
        let Some(keys) = self.endpoint_groups.get(endpoint).cloned() else {
            return;
        };
        for key in keys {
            if let Some(group) = self.records.get_mut(&key) {
                let mut shaped = polling.clone();
                shaped["group_ref"] = group["id"].clone();
                group["polling"] = shaped;
            }
        }
    }

    /// Fold one request into its display group and return the group head's
    /// request ref. The head ref is stable in `network.jsonl`, so the caller can
    /// persist a per-request index that survives the bounded `members` list.
    pub fn add(&mut self, mut record: Value) -> String {
        let stream = json!([
            record["page_id"],
            record["session"],
            record["frame_id"],
            record["step_id"],
            record["request"]["method"],
            record["request"]["url"]
        ])
        .to_string();
        let endpoint = Self::endpoint_key(&record);
        let mut polling = self.polling(&endpoint, &record);
        if polling["state"] != "no" {
            let link = self.related_root(&record);
            if link.root.is_some() || !link.candidates.is_empty() {
                polling["root_request_ref"] = json!(link.root);
                polling["related"] = json!(link.related);
                if let Some(reason) = link.reason {
                    if let Some(reasons) = polling["reasons"].as_array_mut() {
                        reasons.push(json!(reason));
                    }
                }
                if !link.candidates.is_empty() {
                    polling["root_candidates"] = json!(link.candidates);
                }
            }
        }
        record["polling"] = polling.clone();
        let previous_key = self.last.get(&stream).cloned();
        let repeated = previous_key
            .as_ref()
            .and_then(|key| self.records.get(key))
            .is_some_and(|previous| fingerprint(previous) == fingerprint(&record));
        if repeated {
            let previous = self
                .records
                .get_mut(previous_key.as_ref().unwrap())
                .unwrap();
            let head = previous["id"].as_str().unwrap_or("").to_string();
            let count = previous["count"].as_u64().unwrap_or(1) + 1;
            previous["count"] = json!(count);
            previous["member_count"] = json!(count);
            previous["last_ms"] = record["finished_ms"].clone();
            previous["last_request_id"] = record["request_id"].clone();
            let members = previous["members"].as_array_mut();
            if let Some(members) = members {
                if members.len() < MAX_MEMBERS {
                    if let Some(id) = record["id"].as_str() {
                        members.push(json!(id));
                        self.bytes += id.len() + 4;
                    }
                } else {
                    previous["members_truncated"] = json!(true);
                }
            }
            // Polling is a property of the endpoint, not of the group that saw
            // the sample, so refresh every group of this endpoint after each
            // request.
            self.apply_polling(&endpoint, &polling);
            head
        } else {
            record["count"] = json!(1);
            record["member_count"] = json!(1);
            record["last_ms"] = record["finished_ms"].clone();
            record["members"] = json!(record["id"].as_str().map(|id| vec![id]).unwrap_or_default());
            record["members_truncated"] = json!(false);
            self.sequence += 1;
            let key = self.sequence.to_string();
            let head = record["id"].as_str().unwrap_or("").to_string();
            self.bytes += record.to_string().len();
            self.last.insert(stream, key.clone());
            self.records.insert(key.clone(), record);
            self.endpoint_groups
                .entry(endpoint.clone())
                .or_default()
                .push(key);
            // Polling is a property of the endpoint, not of the group that saw
            // the sample, so refresh every group of this endpoint after each
            // request.
            self.apply_polling(&endpoint, &polling);
            head
        }
    }
    pub fn take(&mut self) -> BTreeMap<String, Value> {
        self.last.clear();
        self.endpoint_groups.clear();
        self.bytes = 0;
        std::mem::take(&mut self.records)
    }
}

/// Record, as auxiliary candidates only, which assigned requests might have
/// started a timer-originated request.
///
/// A timer callback's scheduling site does not identify which action started it,
/// and a shared business key only proves that two requests concern the same
/// object. Neither shows that this action started this timer: a page-load
/// interval whose first fire lands inside a click window shares a product key
/// with an unrelated button but was already running before the click. Request
/// start times also cannot prove timer registration time, so a repeated
/// sequence that merely begins after the root does not turn an inferred
/// relation into an assignment. The relation therefore never upgrades
/// attribution; it only records `root_candidates` for review.
///
/// Returns the number of requests that gained candidates.
pub(crate) fn mark_polling_root_candidates(records: &mut [Value]) -> usize {
    struct Root {
        id: String,
        session: String,
        started: u64,
        method_get: bool,
        keys: BusinessKeys,
    }
    // Index requests assigned by their own evidence, before any inference, so a
    // later polling member cannot chain onto an earlier member instead of the
    // real root.
    let roots: Vec<Root> = records
        .iter()
        .filter(|record| record["attribution"]["state"] == "assigned")
        .filter(|record| record["stack_source"] != "timer")
        .filter_map(|record| {
            Some(Root {
                id: record["id"].as_str()?.to_string(),
                session: record["session"].as_str()?.to_string(),
                started: record["started_ms"].as_u64()?,
                method_get: record["request"]["method"]
                    .as_str()
                    .is_some_and(|method| method.eq_ignore_ascii_case("GET")),
                keys: business_keys(record),
            })
        })
        .collect();
    let mut marked = 0;
    for record in records.iter_mut() {
        if record["attribution"]["state"] != "unassigned" || record["attribution"]["final"] != true
        {
            continue;
        }
        let timer = record["attribution"]["reasons"]
            .as_array()
            .is_some_and(|reasons| {
                reasons
                    .iter()
                    .any(|reason| reason.as_str() == Some("timer_initiator"))
            });
        if !timer {
            continue;
        }
        let Some(started) = record["started_ms"].as_u64() else {
            continue;
        };
        let Some(session) = record["session"].as_str() else {
            continue;
        };
        let keys = business_keys(record);
        if keys.is_empty() {
            continue;
        }
        let matching: Vec<&Root> = roots
            .iter()
            .filter(|root| {
                root.session == session
                    && !root.method_get
                    && root.started <= started
                    && started - root.started <= RELATED_WINDOW_MS
                    && !root.keys.is_disjoint(&keys)
            })
            .collect();
        if matching.is_empty() {
            continue;
        }
        let ids: Vec<Value> = matching.iter().map(|root| json!(root.id)).collect();
        mark_root_candidate(record, ids);
        marked += 1;
    }
    marked
}

/// Keep an inferred root visible as an auxiliary candidate without promoting
/// it to an assignment. The request's own evidence does not show that this
/// action started it.
fn mark_root_candidate(record: &mut Value, candidates: Vec<Value>) {
    let attribution = &mut record["attribution"];
    attribution["root_candidates"] = json!(candidates);
    if let Some(reasons) = attribution["reasons"].as_array_mut() {
        if !reasons
            .iter()
            .any(|reason| reason.as_str() == Some("polling_root_candidate"))
        {
            reasons.push(json!("polling_root_candidate"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn url_headers_are_redacted_case_insensitively_and_idempotently() {
        for header in ["Location", "LOCATION", "location", "Referer", "rEfErEr"] {
            for destination in [
                "/login?code=SYNTH_CODE&returnTo=%2Fcb%3Fticket%3DSYNTH_TICKET",
                "https://example.test/cb?ticket=SYNTH_TICKET#SYNTH_FRAGMENT",
            ] {
                let mut record = json!({"headers": {header: destination}});
                redact(&mut record);
                assert_eq!(record["headers"][header], "[REDACTED]");
                let once = record.clone();
                redact(&mut record);
                assert_eq!(record, once);
            }
        }
    }
    #[test]
    fn nested_redirect_challenges_and_authorization_codes_are_redacted() {
        let mut record = json!({
            "url": "https://example.test/login?code=secret-code&returnTo=%2Flogin%3Fticket%3Dsecret-ticket&order=123",
            "headers": {"Cookie": "secret-cookie", "Authorization": "secret-auth"},
            "body": "{\"returnTo\":\"/login?code=secret-nested\",\"token\":\"secret-token\"}"
        });
        redact(&mut record);
        assert!(!record.to_string().contains("secret-"));
        assert!(record["url"].as_str().unwrap().contains("order=123"));
        // Idempotence matters when a recorder and a presentation layer both redact.
        let once = record.clone();
        redact(&mut record);
        assert_eq!(record, once);
    }
    #[test]
    fn optional_redaction_removes_secrets_without_losing_business_fields() {
        let original = json!({"request":{"url":"https://example.com/?token=raw-token&order=123","headers":{"Cookie":"sid=raw-cookie","Authorization":"raw-auth"},"postData":"{\"password\":\"raw-password\",\"name\":\"alice\"}"},"body":"{\"token\":\"raw-body\",\"status\":\"confirmed\"}"});
        let mut filtered = original.clone();
        redact(&mut filtered);
        assert!(original.to_string().contains("raw-cookie"));
        for secret in [
            "raw-token",
            "raw-cookie",
            "raw-auth",
            "raw-password",
            "raw-body",
        ] {
            assert!(!filtered.to_string().contains(secret));
        }
        assert!(filtered.to_string().contains("confirmed"));
        assert!(filtered.to_string().contains("alice"));
    }
    #[test]
    fn repeated_polling_folds_but_business_transition_does_not() {
        let record = json!({"request":{"method":"GET","url":"https://example.com/status"},"response":{"status":200},"body":"waiting"});
        let mut groups = Groups::new();
        groups.add(record.clone());
        groups.add(record.clone());
        let mut confirmed = record.clone();
        confirmed["body"] = json!("confirmed");
        groups.add(confirmed);
        assert_eq!(groups.records.len(), 2);
        assert!(groups.records.values().any(|r| r["count"] == 2));
        groups.add(record);
        assert_eq!(
            groups.records.len(),
            3,
            "a return to waiting is a new transition, not an earlier duplicate"
        );
    }

    fn poll_record(id: u64, url: &str, step: Value) -> Value {
        json!({
            "id":format!("req-{id}"),"request_id":format!("r{id}"),
            "page_id":"page","session":"","frame_id":"main","step_id":step,
            "request":{"method":"GET","url":url},"response":{"status":200},
            "body":"waiting","started_ms":1_000+id*1_000,"finished_ms":1_010+id*1_000
        })
    }

    fn post_record(id: u64, url: &str, body: Value, started: u64) -> Value {
        json!({
            "id":format!("req-{id}"),"request_id":format!("r{id}"),
            "page_id":"page","session":"","frame_id":"main","step_id":1,
            "request":{"method":"POST","url":url},"response":{"status":200},
            "body":body,"started_ms":started,"finished_ms":started+10
        })
    }

    fn status_group(groups: &Groups) -> &Value {
        groups
            .records
            .values()
            .find(|record| {
                record["request"]["url"]
                    .as_str()
                    .is_some_and(|url| url.ends_with("/status"))
            })
            .unwrap()
    }

    #[test]
    fn two_prior_posts_without_a_business_key_leave_the_root_ambiguous() {
        let mut groups = Groups::new();
        groups.add(post_record(
            0,
            "https://example.com/log",
            json!("{\"action\":\"logged\"}"),
            1_000,
        ));
        groups.add(post_record(
            1,
            "https://example.com/order",
            json!("{}"),
            1_100,
        ));
        for id in 2..5u64 {
            groups.add(poll_record(id, "https://example.com/status", json!(1)));
        }
        let status = status_group(&groups);
        assert_eq!(status["polling"]["state"], "yes");
        assert_eq!(status["polling"]["related"], "ambiguous");
        assert_eq!(status["polling"]["root_request_ref"], Value::Null);
        assert_eq!(
            status["polling"]["root_candidates"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(status["polling"]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("multiple_root_candidates")));
    }

    #[test]
    fn a_single_prior_post_without_a_verifiable_link_stays_unverified() {
        let mut groups = Groups::new();
        groups.add(post_record(
            0,
            "https://example.com/order",
            json!("{\"action\":\"submit\"}"),
            1_000,
        ));
        for id in 1..4u64 {
            groups.add(poll_record(id, "https://example.com/status", json!(1)));
        }
        let status = status_group(&groups);
        assert_eq!(status["polling"]["state"], "yes");
        assert_eq!(status["polling"]["related"], "none");
        assert_eq!(status["polling"]["root_request_ref"], Value::Null);
        assert_eq!(
            status["polling"]["root_candidates"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(status["polling"]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("no_verifiable_link")));
    }

    #[test]
    fn an_equal_value_in_a_different_field_is_not_a_business_link() {
        let mut groups = Groups::new();
        // The log request carries `id`, the polling response carries
        // `order_id`; the same digits must not tie them together.
        groups.add(post_record(
            0,
            "https://example.com/log",
            json!("{\"id\":\"12345\"}"),
            1_000,
        ));
        for id in 1..4u64 {
            let mut record = poll_record(id, "https://example.com/status", json!(1));
            record["body"] = json!("{\"order_id\":\"12345\",\"status\":\"waiting\"}");
            groups.add(record);
        }
        let status = status_group(&groups);
        assert_eq!(status["polling"]["related"], "none");
        assert_eq!(status["polling"]["root_request_ref"], Value::Null);
        assert!(status["polling"]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("no_verifiable_link")));
    }

    #[test]
    fn a_shared_business_key_selects_the_matching_post() {
        let mut groups = Groups::new();
        groups.add(post_record(
            0,
            "https://example.com/log",
            json!("{\"action\":\"logged\"}"),
            1_000,
        ));
        groups.add(post_record(
            1,
            "https://example.com/order",
            json!("{\"order_id\":\"ORD-1001\"}"),
            1_100,
        ));
        for id in 2..5u64 {
            let mut record = poll_record(id, "https://example.com/status", json!(1));
            record["body"] = json!("{\"order_id\":\"ORD-1001\",\"status\":\"waiting\"}");
            groups.add(record);
        }
        let status = status_group(&groups);
        assert_eq!(status["polling"]["related"], "inferred");
        assert_eq!(status["polling"]["root_request_ref"], "req-1");
        assert!(status["polling"]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("shared_business_key")));
    }

    #[test]
    fn a_polling_member_without_a_step_links_to_an_earlier_assigned_post() {
        // A timer polling member is never assigned on its stack, so it has no
        // step. A shared business key still names the assigned POST that
        // started the polling; order alone never does.
        let mut groups = Groups::new();
        let mut order = assigned_root(0, "POST", "https://example.com/api/order", 1_000, 4);
        order["body"] = json!({"order_id":"ORD-9"});
        groups.add(order);
        for (id, started) in [(1, 1_100), (2, 1_200), (3, 1_300)] {
            let mut poll = timer_record(
                id,
                "GET",
                "https://example.com/api/status?order_id=ORD-9",
                started,
            );
            poll["finished_ms"] = json!(started + 10);
            groups.add(poll);
        }
        let status = groups
            .records
            .values()
            .find(|record| {
                record["request"]["url"]
                    .as_str()
                    .is_some_and(|url| url.contains("/api/status"))
            })
            .expect("polling group");
        assert_eq!(status["polling"]["related"], "inferred");
        assert_eq!(status["polling"]["root_request_ref"], "req-0");
        assert!(status["polling"]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("shared_business_key")));
    }

    #[test]
    fn a_periodic_endpoint_folds_members_and_classifies_polling() {
        let mut groups = Groups::new();
        for id in 0..4u64 {
            groups.add(poll_record(id, "https://example.com/status", Value::Null));
        }
        assert_eq!(groups.records.len(), 1, "identical periodic calls fold");
        let record = groups.records.values().next().unwrap();
        assert_eq!(record["count"], 4);
        assert_eq!(record["members"].as_array().unwrap().len(), 4);
        assert_eq!(record["polling"]["state"], "yes");
        assert_eq!(record["polling"]["related"], "none");
    }

    #[test]
    fn dynamic_query_keeps_evidence_but_still_detects_polling_shape() {
        let mut groups = Groups::new();
        for id in 0..4u64 {
            let url = format!("https://example.com/status?t={id}");
            groups.add(poll_record(id, &url, Value::Null));
        }
        assert_eq!(groups.records.len(), 4, "different URLs stay separate");
        let latest = groups.records.values().last().unwrap();
        assert_eq!(latest["polling"]["state"], "yes");
    }

    #[test]
    fn one_endpoint_reports_the_same_polling_shape_for_every_business_group() {
        let mut groups = Groups::new();
        let mut waiting = poll_record(0, "https://example.com/status", Value::Null);
        waiting["started_ms"] = json!(1_000);
        groups.add(waiting.clone());
        let mut second = waiting.clone();
        second["id"] = json!("req-1");
        second["started_ms"] = json!(1_300);
        groups.add(second);
        // The third sample returns a different body, so it forms its own group
        // while still completing the endpoint's periodic shape.
        let mut confirmed = poll_record(2, "https://example.com/status", Value::Null);
        confirmed["body"] = json!("confirmed");
        confirmed["started_ms"] = json!(1_600);
        groups.add(confirmed);
        assert_eq!(groups.records.len(), 2);
        for record in groups.records.values() {
            assert_eq!(record["polling"]["state"], "yes");
            assert_eq!(record["polling"]["group_ref"], record["id"]);
        }
    }

    #[test]
    fn different_owner_steps_never_share_an_endpoint() {
        let mut groups = Groups::new();
        for id in 0..4u64 {
            groups.add(poll_record(id, "https://example.com/status", json!(1)));
        }
        for id in 4..8u64 {
            groups.add(poll_record(id, "https://example.com/status", json!(2)));
        }
        assert_eq!(groups.records.len(), 2);
        for record in groups.records.values() {
            assert_eq!(record["count"], 4);
            assert_eq!(record["polling"]["state"], "yes");
        }
    }

    fn assigned_root(id: u64, method: &str, url: &str, started: u64, step: u64) -> Value {
        json!({
            "id":format!("req-{id}"),"request_id":format!("r{id}"),
            "page_id":"page","session":"S","frame_id":"main",
            "step_id":step,"stack_source":"script",
            "request":{"method":method,"url":url},"response":{"status":200},
            "started_ms":started,"finished_ms":started+10,
            "attribution":{"state":"assigned","final":true,"step_id":step,
                "confidence":"high","reasons":["stack_frame"]}
        })
    }

    fn timer_record(id: u64, method: &str, url: &str, started: u64) -> Value {
        json!({
            "id":format!("req-{id}"),"request_id":format!("r{id}"),
            "page_id":"page","session":"S","frame_id":"main",
            "step_id":Value::Null,"stack_source":"timer",
            "request":{"method":method,"url":url},"response":{"status":200},
            "started_ms":started,"finished_ms":started+10,
            "attribution":{"state":"unassigned","final":true,"step_id":Value::Null,
                "confidence":"low","reasons":["timer_initiator"]}
        })
    }

    #[test]
    fn a_single_background_timer_sharing_a_sku_stays_unassigned() {
        // A background product request fires once inside the click window; the
        // unrelated button POST carries the same SKU. Sharing the object does
        // not show that this action started the timer, so it must stay
        // unassigned with the inferred root kept as an auxiliary candidate.
        let mut records = vec![
            assigned_root(0, "POST", "https://example.com/api/log?sku=SKU-9", 1_000, 4),
            timer_record(
                1,
                "GET",
                "https://example.com/api/background?sku=SKU-9",
                1_500,
            ),
        ];
        assert_eq!(mark_polling_root_candidates(&mut records), 1);
        let timer = &records[1];
        assert_eq!(timer["step_id"], Value::Null);
        assert_eq!(timer["attribution"]["state"], "unassigned");
        assert_eq!(timer["attribution"]["root_candidates"], json!(["req-0"]));
        assert!(timer["attribution"]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("polling_root_candidate")));
    }

    #[test]
    fn a_single_background_timer_sharing_an_object_id_stays_unassigned() {
        let mut records = vec![
            assigned_root(0, "POST", "https://example.com/api/log?id=OBJ-9", 1_000, 4),
            timer_record(
                1,
                "GET",
                "https://example.com/api/background?id=OBJ-9",
                1_500,
            ),
        ];
        assert_eq!(mark_polling_root_candidates(&mut records), 1);
        assert_eq!(records[1]["attribution"]["state"], "unassigned");
        assert_eq!(
            records[1]["attribution"]["root_candidates"],
            json!(["req-0"])
        );
    }

    #[test]
    fn a_background_sequence_that_predates_the_action_stays_unassigned() {
        // The endpoint already polls before the click; the sample that lands in
        // the window belongs to the pre-existing sequence, not to the action.
        let mut records = vec![
            timer_record(0, "GET", "https://example.com/api/status?sku=SKU-9", 500),
            timer_record(1, "GET", "https://example.com/api/status?sku=SKU-9", 1_000),
            timer_record(2, "GET", "https://example.com/api/status?sku=SKU-9", 1_500),
            assigned_root(3, "POST", "https://example.com/api/log?sku=SKU-9", 2_000, 4),
            timer_record(4, "GET", "https://example.com/api/status?sku=SKU-9", 2_500),
        ];
        assert_eq!(mark_polling_root_candidates(&mut records), 1);
        assert_eq!(records[4]["attribution"]["state"], "unassigned");
        assert_eq!(
            records[4]["attribution"]["root_candidates"],
            json!(["req-3"])
        );
    }

    #[test]
    fn a_repeating_timer_whose_first_fire_lands_after_the_action_stays_unassigned() {
        // A page-load interval shares the SKU with an unrelated button. Its
        // first observed fire lands inside the click window, and later fires
        // make a repeated sequence that begins after the root. Request start
        // times do not show when the timer was registered, so the sequence
        // cannot prove the action started it.
        let mut records = vec![
            assigned_root(0, "POST", "https://example.com/api/log?sku=SKU-9", 1_000, 4),
            timer_record(1, "GET", "https://example.com/api/status?sku=SKU-9", 1_100),
            timer_record(2, "GET", "https://example.com/api/status?sku=SKU-9", 1_600),
            timer_record(3, "GET", "https://example.com/api/status?sku=SKU-9", 2_100),
        ];
        assert_eq!(mark_polling_root_candidates(&mut records), 3);
        for record in &records[1..] {
            assert_eq!(record["step_id"], Value::Null);
            assert_eq!(record["attribution"]["state"], "unassigned");
            assert_eq!(record["attribution"]["root_candidates"], json!(["req-0"]));
            assert!(record["attribution"]["reasons"]
                .as_array()
                .unwrap()
                .contains(&json!("polling_root_candidate")));
        }
    }

    #[test]
    fn a_repeating_timer_with_a_sample_before_the_action_stays_unassigned() {
        // The page-load interval was already observed before the click, so its
        // later samples cannot belong to the action.
        let mut records = vec![
            timer_record(0, "GET", "https://example.com/api/status?id=OBJ-9", 400),
            assigned_root(1, "POST", "https://example.com/api/log?id=OBJ-9", 1_000, 4),
            timer_record(2, "GET", "https://example.com/api/status?id=OBJ-9", 1_100),
            timer_record(3, "GET", "https://example.com/api/status?id=OBJ-9", 1_600),
            timer_record(4, "GET", "https://example.com/api/status?id=OBJ-9", 2_100),
        ];
        assert_eq!(mark_polling_root_candidates(&mut records), 3);
        for record in &records[2..] {
            assert_eq!(record["attribution"]["state"], "unassigned");
            assert_eq!(record["attribution"]["root_candidates"], json!(["req-1"]));
        }
    }

    #[test]
    fn two_assigned_roots_sharing_a_key_keep_both_candidates() {
        // Two POSTs in the same window share the object, so the inferred root is
        // ambiguous. The timer stays unassigned with both roots as candidates.
        let mut records = vec![
            assigned_root(0, "POST", "https://example.com/api/log?sku=SKU-9", 1_000, 4),
            assigned_root(
                1,
                "POST",
                "https://example.com/api/save?sku=SKU-9",
                1_200,
                5,
            ),
            timer_record(2, "GET", "https://example.com/api/status?sku=SKU-9", 1_500),
        ];
        assert_eq!(mark_polling_root_candidates(&mut records), 1);
        assert_eq!(records[2]["attribution"]["state"], "unassigned");
        assert_eq!(
            records[2]["attribution"]["root_candidates"],
            json!(["req-0", "req-1"])
        );
    }
}
