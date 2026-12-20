use serde::Serialize;

use crate::{Error, MachineFacts, NotifyWhenDone, http};

pub const PAYLOAD_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    Install,
    FirstBoot,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    Success,
    Failure,
}

// field names are the wire format, so don't rename these
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct Report {
    pub version: u32,
    pub phase: Phase,
    pub status: Status,
    pub error: Option<String>,
    pub hostname: String,
    pub macs: Vec<String>,
    pub serial: Option<String>,
    pub matched_host: Option<usize>,
    pub system_type: String,
    pub image: Option<String>,
    pub image_digest: Option<String>,
    pub target_disk: Option<String>,
}

impl Report {
    #[must_use]
    pub fn new(
        phase: Phase,
        result: Result<(), &Error>,
        hostname: &str,
        facts: &MachineFacts,
    ) -> Self {
        Self {
            version: PAYLOAD_VERSION,
            phase,
            status: if result.is_ok() {
                Status::Success
            } else {
                Status::Failure
            },
            error: result.err().map(ToString::to_string),
            hostname: hostname.to_owned(),
            macs: facts.macs.clone(),
            serial: facts.serial.clone(),
            matched_host: None,
            system_type: "normal".to_owned(),
            image: None,
            image_digest: None,
            target_disk: None,
        }
    }
}

pub fn send(target: &NotifyWhenDone, report: &Report) -> Result<(), Error> {
    let client = http::client(target.cert_fingerprint.as_deref())?;
    http::send_with_retries(&format!("notifying {}", target.url), || {
        http::with_auth(client.post(&target.url), target.auth_token.as_deref()).json(report)
    })
    .map(drop)
}

// a notify problem shouldn't turn a good install into a failed one, or hide the real error
// on a bad one
pub fn send_best_effort(target: Option<&NotifyWhenDone>, report: &Report) {
    if let Some(target) = target
        && let Err(e) = send(target, report)
    {
        tracing::error!("couldn't send notify-when-done: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_shape() {
        let facts = MachineFacts {
            macs: vec!["00:11:22:33:44:55".into()],
            serial: None,
        };
        let mut report = Report::new(Phase::FirstBoot, Ok(()), "edge-kitchen", &facts);
        report.matched_host = Some(0);
        let json = serde_json::to_value(&report).unwrap();
        let field = |key: &str| json.get(key).cloned().unwrap_or_default();
        assert_eq!(field("phase"), "first-boot");
        assert_eq!(field("status"), "success");
        assert_eq!(field("matched-host"), 0);
        assert!(json.get("error").is_some_and(serde_json::Value::is_null));
        assert!(json.get("serial").is_some_and(serde_json::Value::is_null));
        assert!(json.get("auth-token").is_none());
    }
}
