//! SendMail, SmartReply and SmartForward (MS-ASCMD 2.2.1.17, 2.2.1.19,
//! 2.2.1.18).
//!
//! Ported from Z-Push 2.7.7 `lib/request/sendmail.php` and
//! `backend/imap/imap.php` (`SendMail`):
//!
//! - Success is an empty HTTP 200 body; a failure is the command's element
//!   with a Status (common status codes, MS-ASCMD 2.2.3.177.2).
//! - SmartReply/SmartForward fetch the Source message and merge it into
//!   the new one (see [`crate::compose`]) unless ReplaceMime is set. The
//!   original is flagged `\Answered` or `$Forwarded`.
//! - An unknown Source folder is Status 150. A Source message that no
//!   longer exists is left out and the new text is sent alone.
//! - SaveInSentItems stores a copy, flagged `\Seen`, in the Sent mailbox.
//!
//! Beyond Z-Push: a ClientId that was already sent from the device is
//! answered with success without sending again, so a device that lost
//! the response does not send the message twice.

use rustsync_eas::Command;
use rustsync_eas::codepage::compose_mail as cm;
use rustsync_wbxml::{Element, Node};

use super::{Backends, Context, HandlerError, Reply};
use crate::compose::{self, ComposeError, Kind};
use crate::hierarchy;
use crate::imap::{Flags, MailSession};
use crate::smtp::SmtpError;

/// Common `Status` values (MS-ASCMD 2.2.3.177.2).
mod status {
    pub const INVALID_XML: &str = "103";
    pub const INVALID_MIME: &str = "107";
    pub const SERVER_ERROR: &str = "110";
    pub const RETRY_LATER: &str = "111";
    pub const RECIPIENT_UNRESOLVED: &str = "116";
    pub const NO_RECIPIENTS: &str = "119";
    pub const SUBMISSION_FAILED: &str = "120";
    pub const ITEM_NOT_FOUND: &str = "150";
}

/// The parsed request.
#[derive(Debug, Default)]
struct Request {
    client_id: Option<String>,
    save_in_sent: bool,
    replace_mime: bool,
    folder_id: Option<String>,
    item_id: Option<String>,
    mime: Vec<u8>,
}

/// Handles SendMail, SmartReply and SmartForward.
///
/// # Errors
///
/// Returns [`HandlerError::State`] if the state store fails.
pub async fn handle(
    ctx: &Context,
    backends: Backends<'_>,
    body: Option<&Element>,
) -> Result<Reply, HandlerError> {
    let (kind, tag) = match ctx.command {
        Command::SmartReply => (Kind::Reply, cm::SMART_REPLY),
        Command::SmartForward => (Kind::Forward, cm::SMART_FORWARD),
        _ => (Kind::New, cm::SEND_MAIL),
    };
    let fail = |code: &str| Ok(Reply::Wbxml(el(tag).with(el(cm::STATUS).with(code))));
    let Some(req) = body
        .filter(|r| r.page == cm::PAGE && r.tag == tag)
        .map(parse)
    else {
        return fail(status::INVALID_XML);
    };
    if req.mime.is_empty() {
        return fail(status::INVALID_MIME);
    }
    let device = &ctx.device;
    if let Some(id) = &req.client_id
        && backends.state.was_sent(device, id).await?
    {
        tracing::info!(user = %device.user, client_id = %id, "message already sent; not sending again");
        return Ok(Reply::Empty);
    }

    let mut run = Run {
        ctx,
        backends,
        session: None,
    };
    let result = run.send(kind, &req).await;
    if let Some(session) = run.session.take() {
        let _ = session.logout().await;
    }
    match result? {
        None => Ok(Reply::Empty),
        Some(code) => fail(code),
    }
}

fn parse(root: &Element) -> Request {
    let mut req = Request::default();
    for e in root.elements().filter(|e| e.page == cm::PAGE) {
        match e.tag {
            cm::CLIENT_ID => req.client_id = e.text().filter(|t| !t.is_empty()),
            cm::SAVE_IN_SENT_ITEMS => req.save_in_sent = true,
            cm::REPLACE_MIME => req.replace_mime = true,
            cm::MIME => req.mime = content(e),
            cm::SOURCE => {
                let field = |t| e.child(cm::PAGE, t).and_then(Element::text);
                req.folder_id = field(cm::FOLDER_ID);
                req.item_id = field(cm::ITEM_ID);
                // A search result names the message by its LongId.
                if let Some(long) = field(cm::LONG_ID)
                    && let Some((folder, uid)) = crate::search::parse_long_id(&long)
                {
                    req.folder_id = Some(folder.to_owned());
                    req.item_id = Some(uid.to_string());
                }
            }
            _ => {}
        }
    }
    req
}

/// Text and opaque content of an element, as bytes.
fn content(e: &Element) -> Vec<u8> {
    let mut out = Vec::new();
    for c in &e.children {
        match c {
            Node::Text(t) => out.extend_from_slice(t.as_bytes()),
            Node::Opaque(b) => out.extend_from_slice(b),
            Node::Element(_) => {}
        }
    }
    out
}

struct Run<'a> {
    ctx: &'a Context,
    backends: Backends<'a>,
    session: Option<Box<dyn MailSession>>,
}

impl Run<'_> {
    async fn session(&mut self) -> Result<&mut Box<dyn MailSession>, crate::imap::ImapError> {
        if self.session.is_none() {
            let c = &self.ctx.credentials;
            self.session = Some(self.backends.mail.open(&c.user, &c.password).await?);
        }
        self.session.as_mut().ok_or(crate::imap::ImapError::Timeout)
    }

    /// Sends the message; `Some(status)` on failure.
    async fn send(
        &mut self,
        kind: Kind,
        req: &Request,
    ) -> Result<Option<&'static str>, HandlerError> {
        let device = &self.ctx.device;
        let creds = &self.ctx.credentials;

        // The original message, for a reply or forward.
        let mut source = None;
        let mut flag_target = None;
        if kind != Kind::New
            && let (Some(folder), Some(item)) = (&req.folder_id, &req.item_id)
        {
            let Some(mailbox) = self
                .backends
                .state
                .mailbox_name(&device.user, folder)
                .await?
            else {
                return Ok(Some(status::ITEM_NOT_FOUND));
            };
            let uid = item.parse::<u32>().ok();
            if !req.replace_mime
                && let Some(uid) = uid
            {
                let fetched = match self.session().await {
                    Ok(s) => s.fetch(&mailbox, &[uid]).await,
                    Err(e) => Err(e),
                };
                match fetched {
                    Ok(mut v) => source = v.pop().map(|m| m.raw),
                    Err(e) => {
                        tracing::error!(user = %device.user, %mailbox, "fetching source: {e}");
                        return Ok(Some(status::RETRY_LATER));
                    }
                }
                if source.is_none() {
                    tracing::info!(user = %device.user, %mailbox, uid, "source message is gone");
                }
            }
            if let Some(uid) = uid {
                flag_target = Some((mailbox, uid));
            }
        }

        let composed = match compose::compose(&req.mime, &creds.user, kind, source.as_deref()) {
            Ok(c) => c,
            Err(ComposeError::InvalidMime) => return Ok(Some(status::INVALID_MIME)),
            Err(ComposeError::NoRecipients) => return Ok(Some(status::NO_RECIPIENTS)),
        };
        if let Err(e) = self
            .backends
            .smtp
            .submit(
                &creds.user,
                &creds.password,
                &composed.envelope,
                &composed.transmit,
            )
            .await
        {
            tracing::warn!(user = %device.user, "sending mail: {e}");
            return Ok(Some(match e {
                _ if e.is_transient() => status::RETRY_LATER,
                SmtpError::RecipientRejected { .. } | SmtpError::InvalidAddress(_) => {
                    status::RECIPIENT_UNRESOLVED
                }
                SmtpError::AuthFailed | SmtpError::Rejected(_) => status::SUBMISSION_FAILED,
                _ => status::SERVER_ERROR,
            }));
        }
        tracing::info!(user = %device.user, recipients = composed.envelope.to.len(),
            bytes = composed.transmit.len(), ?kind, "mail sent");
        if let Some(id) = &req.client_id {
            self.backends.state.mark_sent(device, id).await?;
        }

        // The mail is out; what follows is best effort.
        if let Some((mailbox, uid)) = flag_target {
            let bit = if kind == Kind::Reply {
                Flags::ANSWERED
            } else {
                Flags::FORWARDED
            };
            if let Err(e) = match self.session().await {
                Ok(s) => s.set_flag(&mailbox, uid, bit, true).await,
                Err(e) => Err(e),
            } {
                tracing::warn!(user = %device.user, %mailbox, "flagging source: {e}");
            }
        }
        if req.save_in_sent {
            self.save_sent(&composed.sent_copy).await;
        }
        Ok(None)
    }

    async fn save_sent(&mut self, message: &[u8]) {
        let user = &self.ctx.device.user;
        let session = match self.session().await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(%user, "saving to Sent: {e}");
                return;
            }
        };
        let mailboxes = match session.mailboxes().await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(%user, "saving to Sent: {e}");
                return;
            }
        };
        let Some(sent) = hierarchy::sent(&mailboxes).map(str::to_owned) else {
            tracing::warn!(%user, "no Sent mailbox; copy not saved");
            return;
        };
        if let Err(e) = session.append(&sent, Flags(Flags::SEEN), message).await {
            tracing::warn!(%user, %sent, "saving to Sent: {e}");
        }
    }
}

fn el(tag: u8) -> Element {
    Element::new(cm::PAGE, tag)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use rustsync_eas::Command;
    use rustsync_eas::codepage::compose_mail as cm;
    use rustsync_wbxml::{Element, Node};

    use super::handle;
    use crate::handlers::{Backends, Reply, test_context};
    use crate::imap::fake::FakeMail;
    use crate::imap::{Flags, SpecialUse};
    use crate::smtp::fake::{FakeSmtp, Mode};
    use crate::state::StateStore;

    const MIME: &str = "From: nuno@example.org\r\nTo: a@example.org\r\nBcc: b@example.org\r\n\
Subject: hello\r\n\r\nHi there\r\n";
    const ORIGINAL: &str =
        "From: a@example.org\r\nTo: nuno@example.org\r\nSubject: question\r\n\r\nHow are you?\r\n";

    struct Env {
        state: StateStore,
        mail: FakeMail,
        smtp: FakeSmtp,
        inbox: String,
    }

    async fn env() -> Env {
        let state = StateStore::in_memory().unwrap();
        let ids = state
            .folder_ids("nuno@example.org", vec!["INBOX".into(), "Sent".into()])
            .await
            .unwrap();
        let mail = FakeMail::with_mailboxes(&[("INBOX", None), ("Sent", Some(SpecialUse::Sent))]);
        Env {
            state,
            mail,
            smtp: FakeSmtp::default(),
            inbox: ids["INBOX"].to_string(),
        }
    }

    fn request(
        tag: u8,
        client_id: &str,
        save: bool,
        mime: &str,
        source: Option<(&str, &str)>,
    ) -> Element {
        let mut r =
            Element::new(cm::PAGE, tag).with(Element::new(cm::PAGE, cm::CLIENT_ID).with(client_id));
        if save {
            r = r.with(Element::new(cm::PAGE, cm::SAVE_IN_SENT_ITEMS));
        }
        if let Some((folder, item)) = source {
            r = r.with(
                Element::new(cm::PAGE, cm::SOURCE)
                    .with(Element::new(cm::PAGE, cm::FOLDER_ID).with(folder))
                    .with(Element::new(cm::PAGE, cm::ITEM_ID).with(item)),
            );
        }
        r.with(Element::new(cm::PAGE, cm::MIME).with(Node::Opaque(mime.as_bytes().to_vec())))
    }

    /// `None` for success (empty reply), else the Status.
    async fn run(env: &Env, command: Command, body: Element) -> Option<String> {
        let backends = Backends {
            state: &env.state,
            mail: &env.mail,
            smtp: &env.smtp,
            push: &crate::push::Push::new(crate::config::PushConfig::default()),
            dav: None,
            gal: &crate::gal::Cache::default(),
            sieve: None,
        };
        match handle(&test_context(command), backends, Some(&body))
            .await
            .unwrap()
        {
            Reply::Empty => None,
            Reply::Wbxml(doc) => {
                let expected = match command {
                    Command::SmartReply => cm::SMART_REPLY,
                    Command::SmartForward => cm::SMART_FORWARD,
                    _ => cm::SEND_MAIL,
                };
                assert_eq!(doc.tag, expected);
                rustsync_wbxml::encode(&doc).unwrap();
                doc.child(cm::PAGE, cm::STATUS).and_then(Element::text)
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn source_by_long_id() {
        let root = Element::new(cm::PAGE, cm::SMART_REPLY).with(
            Element::new(cm::PAGE, cm::SOURCE)
                .with(Element::new(cm::PAGE, cm::LONG_ID).with("7:42")),
        );
        let req = super::parse(&root);
        assert_eq!(req.folder_id.as_deref(), Some("7"));
        assert_eq!(req.item_id.as_deref(), Some("42"));
    }

    #[tokio::test]
    async fn sends_saves_and_does_not_send_twice() {
        let env = env().await;
        let req = request(cm::SEND_MAIL, "c1", true, MIME, None);
        assert_eq!(run(&env, Command::SendMail, req.clone()).await, None);
        {
            let out = env.smtp.outbox();
            assert_eq!(out.sent.len(), 1);
            let (envelope, msg) = &out.sent[0];
            assert_eq!(envelope.to, ["a@example.org", "b@example.org"]);
            assert!(!String::from_utf8_lossy(msg).contains("Bcc:"));
        }
        {
            let server = env.mail.server();
            let copy = server.folders["Sent"].messages.values().next().unwrap();
            assert_eq!(copy.flags, Flags(Flags::SEEN));
            assert!(String::from_utf8_lossy(&copy.raw).contains("Bcc: b@example.org"));
        }

        // The device lost the reply and sends the same ClientId again.
        assert_eq!(run(&env, Command::SendMail, req).await, None);
        assert_eq!(env.smtp.outbox().sent.len(), 1);

        // Without SaveInSentItems nothing more is stored.
        let req = request(cm::SEND_MAIL, "c2", false, MIME, None);
        assert_eq!(run(&env, Command::SendMail, req).await, None);
        assert_eq!(env.smtp.outbox().sent.len(), 2);
        assert_eq!(env.mail.server().folders["Sent"].messages.len(), 1);
    }

    #[tokio::test]
    async fn smart_reply_and_forward() {
        let env = env().await;
        let uid = env.mail.server().append("INBOX", 0, 0, ORIGINAL);
        let uid_s = uid.to_string();
        let src = Some((env.inbox.as_str(), uid_s.as_str()));

        let req = request(cm::SMART_REPLY, "r1", false, MIME, src);
        assert_eq!(run(&env, Command::SmartReply, req).await, None);
        let req = request(cm::SMART_FORWARD, "f1", false, MIME, src);
        assert_eq!(run(&env, Command::SmartForward, req).await, None);

        let out = env.smtp.outbox();
        let reply = String::from_utf8_lossy(&out.sent[0].1).into_owned();
        let parsed = mail_parser::MessageParser::default()
            .parse(reply.as_bytes())
            .unwrap();
        assert!(
            parsed.body_text(0).unwrap().contains("> How are you?"),
            "{reply}"
        );
        let flags = env.mail.server().folders["INBOX"].messages[&uid].flags;
        assert!(flags.has(Flags::ANSWERED) && flags.has(Flags::FORWARDED));
    }

    #[tokio::test]
    async fn failures() {
        let env = env().await;
        // Unknown source folder.
        let req = request(cm::SMART_REPLY, "x1", false, MIME, Some(("999", "1")));
        assert_eq!(
            run(&env, Command::SmartReply, req).await.as_deref(),
            Some("150")
        );
        // Source message gone: the new text is sent alone.
        let req = request(cm::SMART_REPLY, "x2", false, MIME, Some((&env.inbox, "77")));
        assert_eq!(run(&env, Command::SmartReply, req).await, None);
        // No recipients, no MIME, wrong root.
        let req = request(cm::SEND_MAIL, "x3", false, "Subject: x\r\n\r\nx", None);
        assert_eq!(
            run(&env, Command::SendMail, req).await.as_deref(),
            Some("119")
        );
        let req = Element::new(cm::PAGE, cm::SEND_MAIL);
        assert_eq!(
            run(&env, Command::SendMail, req).await.as_deref(),
            Some("107")
        );
        let req = request(cm::SMART_FORWARD, "x4", false, MIME, None);
        assert_eq!(
            run(&env, Command::SendMail, req).await.as_deref(),
            Some("103")
        );

        for (mode, code) in [
            (Mode::RejectRecipients, "116"),
            (Mode::AuthFail, "120"),
            (Mode::Down, "111"),
        ] {
            env.smtp.outbox().mode = mode;
            let req = request(cm::SEND_MAIL, "y", false, MIME, None);
            assert_eq!(
                run(&env, Command::SendMail, req).await.as_deref(),
                Some(code)
            );
        }
        // A failed send is not remembered: the device may retry.
        env.smtp.outbox().mode = Mode::Accept;
        let req = request(cm::SEND_MAIL, "y", false, MIME, None);
        assert_eq!(run(&env, Command::SendMail, req).await, None);
    }
}
