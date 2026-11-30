//! Settings (MS-ASCMD 2.2.1.18).
//!
//! Ported from Z-Push 2.7.7 `lib/request/settings.php` and the IMAP
//! backend's `Settings` (`backend/imap/imap.php`):
//!
//! - UserInformation Get returns the login as the SMTP address, inside
//!   Accounts/Account from 14.1 on, as Z-Push does.
//! - DeviceInformation Set stores the device's model, name, OS and user
//!   agent, as Provision does.
//! - RightsManagementInformation Get is Status 168 (IRM disabled), as in
//!   Z-Push.
//! - DevicePassword Set (password recovery) is Status 7, denied by
//!   policy: rustsync keeps no device passwords. Z-Push answers without
//!   a status.
//! - Oof Get and Set read and write a vacation rule in the user's Sieve
//!   script over ManageSieve ([`crate::oof`]). Z-Push's IMAP backend always
//!   reports it off and cannot set it. Without `[sieve]`, Get reports it
//!   off and Set fails with Status 4.
//!
//! The response lists the properties in Z-Push's order: Oof Get,
//! UserInformation, RightsManagementInformation, Oof Set, DevicePassword,
//! DeviceInformation.

use rustsync_eas::ProtocolVersion;
use rustsync_eas::codepage::settings as st;
use rustsync_wbxml::Element;

use super::provision::parse_device_info;
use super::{Backends, Context, HandlerError, Reply};
use crate::oof::{self, Audience, Settings};
use crate::search::parse_time;
use crate::sieve::Script;

/// Settings `Status` values (MS-ASCMD 2.2.3.177.15).
mod status {
    pub const SUCCESS: &str = "1";
    pub const PROTOCOL_ERROR: &str = "2";
    pub const SERVER_UNAVAILABLE: &str = "4";
    pub const INVALID_ARGUMENTS: &str = "5";
    pub const DENIED_BY_POLICY: &str = "7";
    /// Common status 168: IRM is disabled.
    pub const IRM_DISABLED: &str = "168";
}

/// Handles a Settings request.
///
/// # Errors
///
/// Returns [`HandlerError::State`] if the state store fails.
pub async fn handle(
    ctx: &Context,
    backends: Backends<'_>,
    body: Option<&Element>,
) -> Result<Reply, HandlerError> {
    let Some(root) = body.filter(|r| r.page == st::PAGE && r.tag == st::SETTINGS) else {
        return Ok(Reply::Wbxml(
            el(st::SETTINGS).with(text(st::STATUS, status::PROTOCOL_ERROR)),
        ));
    };
    let mut oof_get = None;
    let mut oof_set = None;
    let mut user_info = false;
    let mut rights = false;
    let mut password = false;
    let mut device = None;
    for prop in root.elements().filter(|e| e.page == st::PAGE) {
        let get = prop.child(st::PAGE, st::GET);
        let set = prop.child(st::PAGE, st::SET);
        match (prop.tag, get, set) {
            (st::OOF, Some(g), _) => {
                oof_get = Some(
                    g.child(st::PAGE, st::BODY_TYPE)
                        .and_then(Element::text)
                        .is_some_and(|t| t.trim().eq_ignore_ascii_case("HTML")),
                );
            }
            (st::OOF, None, Some(s)) => oof_set = Some(parse_oof(s)),
            (st::USER_INFORMATION, Some(_), _) => user_info = true,
            (st::RIGHTS_MANAGEMENT_INFORMATION, Some(_), _) => rights = true,
            (st::DEVICE_PASSWORD, _, Some(_)) => password = true,
            (st::DEVICE_INFORMATION, _, Some(s)) => device = Some(parse_device_info(s)),
            _ => {
                tracing::info!(user = %ctx.device.user, tag = prop.tag, "unexpected Settings property");
            }
        }
    }

    let mut out = el(st::SETTINGS).with(text(st::STATUS, status::SUCCESS));
    if let Some(html) = oof_get {
        let (code, settings) = get_oof(ctx, backends).await;
        let mut get = el(st::GET);
        if let Some(s) = settings {
            get.children = oof_elements(&s, html).into_iter().map(Into::into).collect();
        }
        out = out.with(el(st::OOF).with(text(st::STATUS, code)).with(get));
    }
    if user_info {
        out = out.with(
            el(st::USER_INFORMATION)
                .with(text(st::STATUS, status::SUCCESS))
                .with(el(st::GET).with(user_information(ctx))),
        );
    }
    if rights {
        out = out.with(
            el(st::RIGHTS_MANAGEMENT_INFORMATION)
                .with(text(st::STATUS, status::IRM_DISABLED))
                .with(el(st::GET)),
        );
    }
    if let Some(set) = oof_set {
        let code = match set {
            Some(s) => set_oof(ctx, backends, &s).await,
            None => status::INVALID_ARGUMENTS,
        };
        out = out.with(el(st::OOF).with(text(st::STATUS, code)));
    }
    if password {
        out = out.with(el(st::DEVICE_PASSWORD).with(text(st::STATUS, status::DENIED_BY_POLICY)));
    }
    if let Some(info) = device {
        backends.state.set_device_info(&ctx.device, info).await?;
        out = out.with(el(st::DEVICE_INFORMATION).with(text(st::STATUS, status::SUCCESS)));
    }
    Ok(Reply::Wbxml(out))
}

/// The UserInformation Get content.
fn user_information(ctx: &Context) -> Element {
    let address = ctx.credentials.user.trim();
    let addresses = el(st::EMAIL_ADDRESSES).with(text(st::SMTP_ADDRESS, address));
    if ctx.version >= ProtocolVersion::V14_1 {
        el(st::ACCOUNTS)
            .with(el(st::ACCOUNT).with(addresses.with(text(st::PRIMARY_SMTP_ADDRESS, address))))
    } else {
        addresses
    }
}

/// Reads an Oof Set; `None` if a value is invalid.
fn parse_oof(set: &Element) -> Option<Settings> {
    let field = |e: &Element, tag| e.child(st::PAGE, tag).and_then(Element::text);
    let mut s = Settings {
        state: field(set, st::OOF_STATE)?
            .trim()
            .parse()
            .ok()
            .filter(|v| *v <= 2)?,
        ..Settings::default()
    };
    if s.state == 2 {
        s.start = Some(parse_time(&field(set, st::START_TIME)?)?);
        s.end = Some(parse_time(&field(set, st::END_TIME)?)?);
        if s.end <= s.start {
            return None;
        }
    }
    for m in set
        .elements()
        .filter(|e| e.page == st::PAGE && e.tag == st::OOF_MESSAGE)
    {
        let audience = if m.child(st::PAGE, st::APPLIES_TO_INTERNAL).is_some() {
            Audience::Internal
        } else if m.child(st::PAGE, st::APPLIES_TO_EXTERNAL_KNOWN).is_some() {
            Audience::ExternalKnown
        } else if m.child(st::PAGE, st::APPLIES_TO_EXTERNAL_UNKNOWN).is_some() {
            Audience::ExternalUnknown
        } else {
            return None;
        };
        let enabled = field(m, st::ENABLED).is_some_and(|v| v.trim() == "1");
        let text: String = field(m, st::REPLY_MESSAGE)
            .unwrap_or_default()
            .chars()
            .take(oof::MAX_TEXT)
            .collect();
        let html = field(m, st::BODY_TYPE).is_some_and(|t| t.trim().eq_ignore_ascii_case("HTML"));
        s.messages.retain(|x| x.audience != audience);
        s.messages.push(oof::Message {
            audience,
            enabled,
            text,
            html,
        });
    }
    Some(s)
}

/// The Oof Get content for `s`, with texts in the requested body type.
fn oof_elements(s: &Settings, html: bool) -> Vec<Element> {
    let time = |t: i64| {
        chrono::DateTime::from_timestamp(t, 0)
            .unwrap_or_default()
            .format("%Y-%m-%dT%H:%M:%S.000Z")
            .to_string()
    };
    let mut out = vec![text(st::OOF_STATE, &s.state.to_string())];
    if s.state == 2
        && let (Some(a), Some(b)) = (s.start, s.end)
    {
        out.push(text(st::START_TIME, &time(a)));
        out.push(text(st::END_TIME, &time(b)));
    }
    for (audience, tag) in [
        (Audience::Internal, st::APPLIES_TO_INTERNAL),
        (Audience::ExternalKnown, st::APPLIES_TO_EXTERNAL_KNOWN),
        (Audience::ExternalUnknown, st::APPLIES_TO_EXTERNAL_UNKNOWN),
    ] {
        let Some(m) = s.messages.iter().find(|m| m.audience == audience) else {
            continue;
        };
        let body = match (m.html, html) {
            (true, false) => mail_parser::decoders::html::html_to_text(&m.text),
            (false, true) => text_to_html(&m.text),
            _ => m.text.clone(),
        };
        out.push(
            el(st::OOF_MESSAGE)
                .with(el(tag))
                .with(text(st::ENABLED, if m.enabled { "1" } else { "0" }))
                .with(text(st::REPLY_MESSAGE, &body))
                .with(text(st::BODY_TYPE, if html { "HTML" } else { "Text" })),
        );
    }
    out
}

fn text_to_html(t: &str) -> String {
    let mut out = String::with_capacity(t.len() + 16);
    for c in t.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("<br>\n"),
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

/// The current settings: off without `[sieve]` or a block of ours.
async fn get_oof(ctx: &Context, backends: Backends<'_>) -> (&'static str, Option<Settings>) {
    let Some(sieve) = backends.sieve else {
        return (status::SUCCESS, Some(Settings::default()));
    };
    let c = &ctx.credentials;
    match sieve.active(&c.user, &c.password).await {
        Ok(script) => {
            let s = script.and_then(|s| oof::read(&s.text)).unwrap_or_default();
            (status::SUCCESS, Some(s))
        }
        Err(e) => {
            tracing::error!(user = %ctx.device.user, "reading out-of-office: {e}");
            (status::SERVER_UNAVAILABLE, None)
        }
    }
}

/// Writes the settings into the active script (or a new one).
async fn set_oof(ctx: &Context, backends: Backends<'_>, s: &Settings) -> &'static str {
    let Some(sieve) = backends.sieve else {
        tracing::info!(user = %ctx.device.user, "out-of-office set, but [sieve] is not configured");
        return status::SERVER_UNAVAILABLE;
    };
    let c = &ctx.credentials;
    let current = match sieve.active(&c.user, &c.password).await {
        Ok(cur) => cur,
        Err(e) => {
            tracing::error!(user = %ctx.device.user, "reading Sieve script: {e}");
            return status::SERVER_UNAVAILABLE;
        }
    };
    let block = oof::block(s, &c.user);
    let script = match current {
        Some(cur) => {
            let text = oof::replace(&cur.text, &block);
            if text == cur.text {
                return status::SUCCESS;
            }
            Script {
                name: cur.name,
                text,
            }
        }
        // Nothing to switch off.
        None if block.is_empty() => return status::SUCCESS,
        None => Script {
            name: sieve.new_script_name(),
            text: block,
        },
    };
    match sieve.put_active(&c.user, &c.password, &script).await {
        Ok(()) => {
            tracing::info!(user = %ctx.device.user, script = %script.name, on = s.active(), "out-of-office set");
            status::SUCCESS
        }
        Err(e) => {
            tracing::error!(user = %ctx.device.user, "writing Sieve script: {e}");
            status::SERVER_UNAVAILABLE
        }
    }
}

fn el(tag: u8) -> Element {
    Element::new(st::PAGE, tag)
}

fn text(tag: u8, value: &str) -> Element {
    Element::new(st::PAGE, tag).with(value)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use rustsync_eas::codepage::settings as st;
    use rustsync_eas::{Command, ProtocolVersion};
    use rustsync_wbxml::Element;

    use super::handle;
    use crate::handlers::{Backends, Context, Reply, test_context};
    use crate::imap::fake::FakeMail;
    use crate::sieve::Script;
    use crate::sieve::fake::FakeSieve;
    use crate::state::StateStore;

    fn t(tag: u8, v: &str) -> Element {
        Element::new(st::PAGE, tag).with(v)
    }

    fn e(tag: u8) -> Element {
        Element::new(st::PAGE, tag)
    }

    async fn run(
        ctx: &Context,
        state: &StateStore,
        sieve: Option<&FakeSieve>,
        props: Vec<Element>,
    ) -> Element {
        let mut root = e(st::SETTINGS);
        root.children = props.into_iter().map(Into::into).collect();
        let backends = Backends {
            state,
            mail: &FakeMail::default(),
            smtp: &crate::smtp::fake::NoSubmission,
            push: &crate::push::Push::new(crate::config::PushConfig::default()),
            dav: None,
            gal: &crate::gal::Cache::default(),
            sieve: sieve.map(|s| s as &dyn crate::sieve::ScriptStore),
        };
        let Reply::Wbxml(doc) = handle(ctx, backends, Some(&root)).await.unwrap() else {
            panic!()
        };
        rustsync_wbxml::encode(&doc).unwrap();
        assert_eq!(val(&doc, st::STATUS).as_deref(), Some("1"));
        doc
    }

    fn val(e: &Element, tag: u8) -> Option<String> {
        e.child(st::PAGE, tag).and_then(Element::text)
    }

    fn oof_get(body_type: &str) -> Element {
        e(st::OOF).with(e(st::GET).with(t(st::BODY_TYPE, body_type)))
    }

    fn oof_set(state: &str, extra: Vec<Element>) -> Element {
        let mut set = e(st::SET).with(t(st::OOF_STATE, state));
        for x in extra {
            set = set.with(x);
        }
        e(st::OOF).with(set)
    }

    fn message(applies: u8, text: &str) -> Element {
        e(st::OOF_MESSAGE)
            .with(e(applies))
            .with(t(st::ENABLED, "1"))
            .with(t(st::REPLY_MESSAGE, text))
            .with(t(st::BODY_TYPE, "TEXT"))
    }

    #[tokio::test]
    async fn user_device_password_and_rights() {
        let state = StateStore::in_memory().unwrap();
        let ctx = test_context(Command::Settings);
        state.touch_device(&ctx.device, "iPhone").await.unwrap();
        let doc = run(
            &ctx,
            &state,
            None,
            vec![
                e(st::DEVICE_INFORMATION).with(
                    e(st::SET)
                        .with(t(st::MODEL, "iPhone17,1"))
                        .with(t(st::FRIENDLY_NAME, "Nuno's iPhone"))
                        .with(t(st::OS, "iOS 26.1")),
                ),
                e(st::USER_INFORMATION).with(e(st::GET)),
                e(st::DEVICE_PASSWORD).with(e(st::SET).with(t(st::PASSWORD, "x"))),
                e(st::RIGHTS_MANAGEMENT_INFORMATION).with(e(st::GET)),
            ],
        )
        .await;
        let order: Vec<u8> = doc.elements().map(|x| x.tag).collect();
        assert_eq!(
            order,
            [
                st::STATUS,
                st::USER_INFORMATION,
                st::RIGHTS_MANAGEMENT_INFORMATION,
                st::DEVICE_PASSWORD,
                st::DEVICE_INFORMATION
            ]
        );
        let ui = doc.child(st::PAGE, st::USER_INFORMATION).unwrap();
        let addr = ui
            .child(st::PAGE, st::GET)
            .and_then(|g| g.child(st::PAGE, st::ACCOUNTS))
            .and_then(|a| a.child(st::PAGE, st::ACCOUNT))
            .and_then(|a| a.child(st::PAGE, st::EMAIL_ADDRESSES))
            .unwrap();
        assert_eq!(val(addr, st::SMTP_ADDRESS).unwrap(), "nuno@example.org");
        assert_eq!(
            val(addr, st::PRIMARY_SMTP_ADDRESS).unwrap(),
            "nuno@example.org"
        );
        let rights = doc
            .child(st::PAGE, st::RIGHTS_MANAGEMENT_INFORMATION)
            .unwrap();
        assert_eq!(val(rights, st::STATUS).unwrap(), "168");
        let pw = doc.child(st::PAGE, st::DEVICE_PASSWORD).unwrap();
        assert_eq!(val(pw, st::STATUS).unwrap(), "7");
        let info = state.device_info(&ctx.device).await.unwrap().unwrap();
        assert_eq!(info.friendly_name.as_deref(), Some("Nuno's iPhone"));

        // Before 14.1 the addresses sit directly under Get.
        let mut old = test_context(Command::Settings);
        old.version = ProtocolVersion::V14_0;
        let doc = run(
            &old,
            &state,
            None,
            vec![e(st::USER_INFORMATION).with(e(st::GET))],
        )
        .await;
        let get = doc
            .child(st::PAGE, st::USER_INFORMATION)
            .and_then(|u| u.child(st::PAGE, st::GET))
            .unwrap();
        assert!(get.child(st::PAGE, st::EMAIL_ADDRESSES).is_some());
    }

    #[tokio::test]
    async fn oof_without_sieve() {
        let state = StateStore::in_memory().unwrap();
        let ctx = test_context(Command::Settings);
        let doc = run(&ctx, &state, None, vec![oof_get("Text")]).await;
        let oof = doc.child(st::PAGE, st::OOF).unwrap();
        assert_eq!(val(oof, st::STATUS).unwrap(), "1");
        let get = oof.child(st::PAGE, st::GET).unwrap();
        assert_eq!(val(get, st::OOF_STATE).unwrap(), "0");
        let doc = run(&ctx, &state, None, vec![oof_set("1", vec![])]).await;
        assert_eq!(
            val(doc.child(st::PAGE, st::OOF).unwrap(), st::STATUS).unwrap(),
            "4"
        );
    }

    #[tokio::test]
    async fn oof_set_and_get_through_sieve() {
        let state = StateStore::in_memory().unwrap();
        let ctx = test_context(Command::Settings);
        let sieve = FakeSieve::default();
        *sieve.0.lock().unwrap() = (
            Some(Script {
                name: "roundcube".into(),
                text: "require [\"fileinto\"];\nif true { keep; }\n".into(),
            }),
            false,
        );
        let doc = run(
            &ctx,
            &state,
            Some(&sieve),
            vec![oof_set(
                "2",
                vec![
                    t(st::START_TIME, "2026-12-20T00:00:00.000Z"),
                    t(st::END_TIME, "2027-01-04T00:00:00.000Z"),
                    message(st::APPLIES_TO_INTERNAL, "Back on 4 January."),
                    message(st::APPLIES_TO_EXTERNAL_UNKNOWN, "Away & back soon."),
                ],
            )],
        )
        .await;
        assert_eq!(
            val(doc.child(st::PAGE, st::OOF).unwrap(), st::STATUS).unwrap(),
            "1"
        );
        let script = sieve.script().unwrap();
        assert_eq!(script.name, "roundcube");
        assert!(
            script
                .text
                .starts_with("require [\"fileinto\"];\n# rustsync-oof begin")
        );
        assert!(script.text.contains("vacation"));
        assert!(script.text.ends_with("if true { keep; }\n"));

        let doc = run(&ctx, &state, Some(&sieve), vec![oof_get("HTML")]).await;
        let get = doc
            .child(st::PAGE, st::OOF)
            .and_then(|o| o.child(st::PAGE, st::GET))
            .unwrap();
        assert_eq!(val(get, st::OOF_STATE).unwrap(), "2");
        assert_eq!(
            val(get, st::START_TIME).unwrap(),
            "2026-12-20T00:00:00.000Z"
        );
        let msgs: Vec<&Element> = get
            .elements()
            .filter(|x| x.tag == st::OOF_MESSAGE)
            .collect();
        assert_eq!(msgs.len(), 2);
        assert!(
            msgs[1]
                .child(st::PAGE, st::APPLIES_TO_EXTERNAL_UNKNOWN)
                .is_some()
        );
        assert_eq!(
            val(msgs[1], st::REPLY_MESSAGE).unwrap(),
            "Away &amp; back soon."
        );
        assert_eq!(val(msgs[1], st::BODY_TYPE).unwrap(), "HTML");

        // Off again: the block goes, the rest stays.
        run(&ctx, &state, Some(&sieve), vec![oof_set("0", vec![])]).await;
        assert_eq!(
            sieve.script().unwrap().text,
            "require [\"fileinto\"];\nif true { keep; }\n"
        );

        // Bad values and a failing server.
        let doc = run(&ctx, &state, Some(&sieve), vec![oof_set("2", vec![])]).await;
        assert_eq!(
            val(doc.child(st::PAGE, st::OOF).unwrap(), st::STATUS).unwrap(),
            "5"
        );
        sieve.set_down(true);
        let doc = run(&ctx, &state, Some(&sieve), vec![oof_get("Text")]).await;
        assert_eq!(
            val(doc.child(st::PAGE, st::OOF).unwrap(), st::STATUS).unwrap(),
            "4"
        );
    }

    #[tokio::test]
    async fn oof_creates_a_script_when_there_is_none() {
        let state = StateStore::in_memory().unwrap();
        let ctx = test_context(Command::Settings);
        let sieve = FakeSieve::default();
        run(&ctx, &state, Some(&sieve), vec![oof_set("0", vec![])]).await;
        assert!(sieve.script().is_none(), "nothing to switch off");
        run(
            &ctx,
            &state,
            Some(&sieve),
            vec![oof_set(
                "1",
                vec![message(st::APPLIES_TO_EXTERNAL_KNOWN, "Away")],
            )],
        )
        .await;
        let s = sieve.script().unwrap();
        assert_eq!(s.name, "rustsync");
        assert!(s.text.starts_with("# rustsync-oof begin"));
    }
}
