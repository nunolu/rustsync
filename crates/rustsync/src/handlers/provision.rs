//! Provision (MS-ASPROV, MS-ASCMD 2.2.1.14).
//!
//! Ported from Z-Push 2.7.7 `lib/request/provisioning.php`:
//!
//! - Phase 1: the device asks for policies. We answer with the policy
//!   document and a temporary policy key that is not stored.
//! - Phase 2: the device acknowledges with that key. We issue the final
//!   policy key and store it; later commands must send it.
//!
//! Device information sent with the first Provision (14.1+) is stored.
//! The policy is permissive (Z-Push 2.7.7 `policies.ini` defaults): no
//! device password, no encryption requirement. Remote wipe is never requested.

use rustsync_eas::codepage::{provision as p, settings as s};
use rustsync_wbxml::{Element, Node};

use super::{Context, HandlerError};
use crate::state::{DeviceInfo, StateStore};

/// The only policy type for ActiveSync 12.0 and later.
const POLICY_TYPE_WBXML: &str = "MS-EAS-Provisioning-WBXML";

/// Provision `Status` values (MS-ASPROV 2.2.2.54.1).
mod status {
    pub const SUCCESS: &str = "1";
    pub const PROTOCOL_ERROR: &str = "2";
}

/// Policy `Status` values (MS-ASPROV 2.2.2.54.2).
mod policy_status {
    pub const SUCCESS: &str = "1";
    pub const UNKNOWN_POLICY_TYPE: &str = "3";
}

/// Settings `Status` for DeviceInformation (MS-ASCMD 2.2.3.177.15).
const SETTINGS_SUCCESS: &str = "1";

/// Policy settings sent in `EASProvisionDoc`, in schema order. Values are
/// the Z-Push 2.7.7 `policies.ini` defaults; "no limit" (-1) values and
/// unset values are omitted, as the Z-Push streamer does.
const POLICY: &[(u8, &str)] = &[
    (p::DEVICE_PASSWORD_ENABLED, "0"),
    (p::ALPHANUMERIC_DEVICE_PASSWORD_REQUIRED, "0"),
    (p::DEVICE_ENCRYPTION_ENABLED, "0"),
    (p::ATTACHMENTS_ENABLED, "1"),
    (p::MIN_DEVICE_PASSWORD_LENGTH, "4"),
    (p::MAX_INACTIVITY_TIME_DEVICE_LOCK, "900"),
    (p::MAX_DEVICE_PASSWORD_FAILED_ATTEMPTS, "8"),
    (p::ALLOW_SIMPLE_DEVICE_PASSWORD, "1"),
    (p::DEVICE_PASSWORD_EXPIRATION, "0"),
    (p::DEVICE_PASSWORD_HISTORY, "0"),
    (p::ALLOW_STORAGE_CARD, "1"),
    (p::ALLOW_CAMERA, "1"),
    (p::REQUIRE_DEVICE_ENCRYPTION, "0"),
    (p::ALLOW_UNSIGNED_APPLICATIONS, "1"),
    (p::MIN_DEVICE_PASSWORD_COMPLEX_CHARACTERS, "3"),
    (p::ALLOW_WI_FI, "1"),
    (p::ALLOW_TEXT_MESSAGING, "1"),
    (p::ALLOW_POPIMAP_EMAIL, "1"),
    (p::ALLOW_BLUETOOTH, "2"),
    (p::ALLOW_IR_DA, "1"),
    (p::REQUIRE_MANUAL_SYNC_WHEN_ROAMING, "0"),
    (p::MAX_CALENDAR_AGE_FILTER, "0"),
    (p::ALLOW_HTML_EMAIL, "1"),
    (p::MAX_EMAIL_AGE_FILTER, "0"),
    (p::REQUIRE_SIGNED_SMIME_MESSAGES, "0"),
    (p::REQUIRE_ENCRYPTED_SMIME_MESSAGES, "0"),
    (p::REQUIRE_SIGNED_SMIME_ALGORITHM, "0"),
    (p::REQUIRE_ENCRYPTION_SMIME_ALGORITHM, "0"),
    (p::ALLOW_SMIME_ENCRYPTION_ALGORITHM_NEGOTIATION, "2"),
    (p::ALLOW_SMIME_SOFT_CERTS, "1"),
    (p::ALLOW_BROWSER, "1"),
    (p::ALLOW_CONSUMER_EMAIL, "1"),
    (p::ALLOW_INTERNET_SHARING, "1"),
];

/// Handles a Provision request.
///
/// # Errors
///
/// Returns [`HandlerError::State`] if the policy key cannot be stored.
pub async fn handle(
    ctx: &Context,
    state: &StateStore,
    body: Option<&Element>,
) -> Result<Element, HandlerError> {
    let Some(root) = body.filter(|r| r.page == p::PAGE && r.tag == p::PROVISION) else {
        return Ok(el(p::PROVISION).with(text(p::STATUS, status::PROTOCOL_ERROR)));
    };

    let mut acknowledged = false;
    let mut policy_type: Option<String> = None;
    let mut device_info: Option<DeviceInfo> = None;

    for child in root.elements() {
        match (child.page, child.tag) {
            (p::PAGE, p::REMOTE_WIPE) => acknowledged = true,
            (p::PAGE, p::POLICIES) => {
                if let Some(policy) = child.child(p::PAGE, p::POLICY) {
                    policy_type = policy
                        .child(p::PAGE, p::POLICY_TYPE)
                        .and_then(Element::text);
                    if policy.child(p::PAGE, p::POLICY_KEY).is_some() {
                        acknowledged = true;
                    }
                }
            }
            (s::PAGE, s::DEVICE_INFORMATION) => {
                if let Some(set) = child.child(s::PAGE, s::SET) {
                    device_info = Some(parse_device_info(set));
                }
            }
            _ => tracing::warn!(
                page = child.page,
                tag = child.tag,
                "unexpected element in Provision"
            ),
        }
    }

    if let Some(info) = &device_info {
        state.set_device_info(&ctx.device, info.clone()).await?;
    }

    let type_ok = policy_type
        .as_deref()
        .is_none_or(|t| t == POLICY_TYPE_WBXML);
    let key = new_policy_key();
    if acknowledged && type_ok {
        state.set_policy_key(&ctx.device, key).await?;
        tracing::info!(user = %ctx.device.user, device = %ctx.device.device_id, "device provisioned");
    }

    let mut resp = el(p::PROVISION).with(text(p::STATUS, status::SUCCESS));
    if device_info.is_some() {
        resp = resp.with(
            Element::new(s::PAGE, s::DEVICE_INFORMATION)
                .with(Element::new(s::PAGE, s::STATUS).with(SETTINGS_SUCCESS)),
        );
    }

    let mut policy = el(p::POLICY);
    if let Some(t) = &policy_type {
        policy = policy.with(text(p::POLICY_TYPE, t));
    }
    let pstatus = if type_ok {
        policy_status::SUCCESS
    } else {
        policy_status::UNKNOWN_POLICY_TYPE
    };
    policy = policy
        .with(text(p::STATUS, pstatus))
        .with(text(p::POLICY_KEY, &key.to_string()));
    if !acknowledged && type_ok {
        policy = policy.with(el(p::DATA).with(provision_doc()));
    }
    Ok(resp.with(el(p::POLICIES).with(policy)))
}

fn provision_doc() -> Element {
    let mut doc = el(p::EAS_PROVISION_DOC);
    doc.children = POLICY
        .iter()
        .map(|&(tag, value)| Node::Element(text(tag, value)))
        .collect();
    doc
}

fn parse_device_info(set: &Element) -> DeviceInfo {
    let field = |tag| set.child(s::PAGE, tag).and_then(Element::text);
    DeviceInfo {
        model: field(s::MODEL),
        friendly_name: field(s::FRIENDLY_NAME),
        os: field(s::OS),
        user_agent: field(s::USER_AGENT),
    }
}

/// A random 9-digit policy key, as Z-Push's `GenerateProvisioningPolicyKey`.
fn new_policy_key() -> u32 {
    const LOW: u32 = 100_000_000;
    const SPAN: u32 = 900_000_000;
    let mut buf = [0u8; 4];
    // getrandom only fails on exotic platforms; fall back to the clock.
    if getrandom::fill(&mut buf).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        buf = nanos.to_le_bytes();
    }
    LOW + u32::from_le_bytes(buf) % SPAN
}

fn el(tag: u8) -> Element {
    Element::new(p::PAGE, tag)
}

fn text(tag: u8, value: &str) -> Element {
    Element::new(p::PAGE, tag).with(value)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use rustsync_eas::codepage::{provision as p, settings as s};
    use rustsync_eas::{Command, ProtocolVersion};
    use rustsync_wbxml::Element;

    use super::{POLICY_TYPE_WBXML, handle};
    use crate::handlers::Context;
    use crate::state::{DeviceKey, StateStore};

    fn ctx() -> Context {
        Context {
            device: DeviceKey {
                user: "nuno@example.org".into(),
                device_id: "abc123".into(),
            },
            device_type: "iPhone".into(),
            version: ProtocolVersion::V16_1,
            command: Command::Provision,
        }
    }

    fn policy_request(key: Option<&str>) -> Element {
        let mut policy = Element::new(p::PAGE, p::POLICY)
            .with(Element::new(p::PAGE, p::POLICY_TYPE).with(POLICY_TYPE_WBXML));
        if let Some(k) = key {
            policy = policy
                .with(Element::new(p::PAGE, p::POLICY_KEY).with(k))
                .with(Element::new(p::PAGE, p::STATUS).with("1"));
        }
        Element::new(p::PAGE, p::PROVISION)
            .with(
                Element::new(s::PAGE, s::DEVICE_INFORMATION).with(
                    Element::new(s::PAGE, s::SET)
                        .with(Element::new(s::PAGE, s::MODEL).with("iPhone17,1"))
                        .with(Element::new(s::PAGE, s::OS).with("iOS 26.1")),
                ),
            )
            .with(Element::new(p::PAGE, p::POLICIES).with(policy))
    }

    fn policy_of(resp: &Element) -> &Element {
        resp.child(p::PAGE, p::POLICIES)
            .unwrap()
            .child(p::PAGE, p::POLICY)
            .unwrap()
    }

    #[tokio::test]
    async fn two_phase_provisioning() {
        let state = StateStore::in_memory().unwrap();
        state.touch_device(&ctx().device, "iPhone").await.unwrap();

        // Phase 1: policies with a temporary key, nothing stored.
        let resp = handle(&ctx(), &state, Some(&policy_request(None)))
            .await
            .unwrap();
        assert_eq!(
            resp.child(p::PAGE, p::STATUS).unwrap().text().as_deref(),
            Some("1")
        );
        assert!(resp.child(s::PAGE, s::DEVICE_INFORMATION).is_some());
        let policy = policy_of(&resp);
        let temp = policy
            .child(p::PAGE, p::POLICY_KEY)
            .unwrap()
            .text()
            .unwrap();
        assert_eq!(temp.len(), 9);
        let doc = policy
            .child(p::PAGE, p::DATA)
            .unwrap()
            .child(p::PAGE, p::EAS_PROVISION_DOC)
            .unwrap();
        assert_eq!(
            doc.child(p::PAGE, p::DEVICE_PASSWORD_ENABLED)
                .unwrap()
                .text()
                .as_deref(),
            Some("0")
        );
        assert_eq!(state.policy_key(&ctx().device).await.unwrap(), None);
        let info = state.device_info(&ctx().device).await.unwrap().unwrap();
        assert_eq!(info.model.as_deref(), Some("iPhone17,1"));

        // Phase 2: acknowledgement, final key stored, no policy data.
        let resp = handle(&ctx(), &state, Some(&policy_request(Some(&temp))))
            .await
            .unwrap();
        let policy = policy_of(&resp);
        assert!(policy.child(p::PAGE, p::DATA).is_none());
        let fin: u32 = policy
            .child(p::PAGE, p::POLICY_KEY)
            .unwrap()
            .text()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(state.policy_key(&ctx().device).await.unwrap(), Some(fin));
    }

    #[tokio::test]
    async fn rejects_unknown_policy_type() {
        let state = StateStore::in_memory().unwrap();
        let req = Element::new(p::PAGE, p::PROVISION).with(
            Element::new(p::PAGE, p::POLICIES).with(
                Element::new(p::PAGE, p::POLICY)
                    .with(Element::new(p::PAGE, p::POLICY_TYPE).with("MS-WAP-Provisioning-XML")),
            ),
        );
        let resp = handle(&ctx(), &state, Some(&req)).await.unwrap();
        let policy = policy_of(&resp);
        assert_eq!(
            policy.child(p::PAGE, p::STATUS).unwrap().text().as_deref(),
            Some("3")
        );
        assert!(policy.child(p::PAGE, p::DATA).is_none());
    }

    #[tokio::test]
    async fn missing_body_is_protocol_error() {
        let state = StateStore::in_memory().unwrap();
        let resp = handle(&ctx(), &state, None).await.unwrap();
        assert_eq!(
            resp.child(p::PAGE, p::STATUS).unwrap().text().as_deref(),
            Some("2")
        );
    }
}
