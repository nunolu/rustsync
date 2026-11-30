//! ItemOperations (MS-ASCMD 2.2.1.10).
//!
//! Ported from Z-Push 2.7.7 `lib/request/itemoperations.php` and
//! `backend/imap/imap.php` (`GetAttachmentData`, `EmptyFolder`):
//!
//! - Fetch by FileReference returns one attachment, base64 encoded, with
//!   its content type. A Range (`first-last`) returns that slice plus
//!   Range and Total (MS-ASCMD 2.2.3.140); Z-Push ignores Range.
//! - Fetch by CollectionId and ServerId returns the whole message with the
//!   requested body preferences, or the collection's remembered ones.
//!   A search result is fetched by its `search:LongId` instead, which the
//!   response repeats.
//! - EmptyFolderContents deletes every message of a folder. Subfolders are
//!   kept: Z-Push deletes them too, which is folder management and comes
//!   with FolderDelete.
//! - Move (conversations) is not supported (Status 3, as in Z-Push).
//! - Multipart responses (`MS-ASAcceptMultiPart`) are not supported; data
//!   is always inline.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rustsync_eas::codepage::{
    air_sync as s, air_sync_base as asb, item_operations as io, search as sr,
};
use rustsync_wbxml::{Element, Node};

use super::sync::{CollectionState, SyncOptions, parse_options};
use super::{Backends, Context, HandlerError, Reply};
use crate::imap::{ImapError, MailSession};
use crate::mail::{self, Rendering};
use crate::search;

/// ItemOperations `Status` values (MS-ASCMD 2.2.3.177.8).
mod status {
    pub const SUCCESS: &str = "1";
    pub const PROTOCOL_ERROR: &str = "2";
    pub const SERVER_ERROR: &str = "3";
    pub const BYTE_RANGE_INVALID: &str = "8";
    pub const CONVERSION_FAILED: &str = "14";
    pub const INVALID_ATTACHMENT: &str = "15";
}

/// Handles an ItemOperations request.
///
/// # Errors
///
/// Returns [`HandlerError::State`] if the state store fails.
pub async fn handle(
    ctx: &Context,
    backends: Backends<'_>,
    body: Option<&Element>,
) -> Result<Reply, HandlerError> {
    let Some(root) = body.filter(|r| r.page == io::PAGE && r.tag == io::ITEM_OPERATIONS) else {
        return Ok(Reply::Wbxml(
            el(io::ITEM_OPERATIONS).with(text(io::STATUS, status::PROTOCOL_ERROR)),
        ));
    };
    let mut run = Run {
        ctx,
        backends,
        session: None,
    };
    let mut response = el(io::RESPONSE);
    for op in root.elements().filter(|e| e.page == io::PAGE) {
        let reply = match op.tag {
            io::FETCH => run.fetch(op).await?,
            io::EMPTY_FOLDER_CONTENTS => run.empty(op).await?,
            io::MOVE => el(io::MOVE).with(text(io::STATUS, status::SERVER_ERROR)),
            _ => continue,
        };
        response = response.with(reply);
    }
    if let Some(session) = run.session.take() {
        let _ = session.logout().await;
    }
    Ok(Reply::Wbxml(
        el(io::ITEM_OPERATIONS)
            .with(text(io::STATUS, status::SUCCESS))
            .with(response),
    ))
}

struct Run<'a> {
    ctx: &'a Context,
    backends: Backends<'a>,
    session: Option<Box<dyn MailSession>>,
}

impl Run<'_> {
    async fn session(&mut self) -> Result<&mut Box<dyn MailSession>, ImapError> {
        if self.session.is_none() {
            let c = &self.ctx.credentials;
            self.session = Some(self.backends.mail.open(&c.user, &c.password).await?);
        }
        self.session.as_mut().ok_or(ImapError::Timeout)
    }

    async fn mailbox(&mut self, collection_id: &str) -> Result<Option<String>, HandlerError> {
        Ok(self
            .backends
            .state
            .mailbox_name(&self.ctx.device.user, collection_id)
            .await?)
    }

    async fn fetch(&mut self, op: &Element) -> Result<Element, HandlerError> {
        let options = op.child(io::PAGE, io::OPTIONS);
        if let Some(reference) = op
            .child(asb::PAGE, asb::FILE_REFERENCE)
            .and_then(Element::text)
        {
            let range = options
                .and_then(|o| o.child(io::PAGE, io::RANGE))
                .and_then(Element::text);
            return self.attachment(&reference, range.as_deref()).await;
        }
        let mut collection = op.child(s::PAGE, s::COLLECTION_ID).and_then(Element::text);
        let mut server_id = op.child(s::PAGE, s::SERVER_ID).and_then(Element::text);
        // A search result is fetched by its LongId (Z-Push: `folder:uid`).
        let long_id = op.child(sr::PAGE, sr::LONG_ID).and_then(Element::text);
        if let Some((folder, uid)) = long_id.as_deref().and_then(search::parse_long_id) {
            collection = Some(folder.to_owned());
            server_id = Some(uid.to_string());
        } else if long_id.is_some() {
            server_id = Some(String::new());
            collection = Some(String::new());
        }
        let (Some(collection), Some(server_id)) = (collection, server_id) else {
            return Ok(el(io::FETCH).with(text(io::STATUS, status::PROTOCOL_ERROR)));
        };
        let reply = |code: &str| {
            let fetch = el(io::FETCH).with(text(io::STATUS, code));
            let fetch = match &long_id {
                Some(id) => fetch.with(Element::new(sr::PAGE, sr::LONG_ID).with(id.as_str())),
                None => fetch
                    .with(Element::new(s::PAGE, s::COLLECTION_ID).with(collection.as_str()))
                    .with(Element::new(s::PAGE, s::SERVER_ID).with(server_id.as_str())),
            };
            fetch.with(Element::new(s::PAGE, s::CLASS).with("Email"))
        };
        let (Some(mailbox), Ok(uid)) = (self.mailbox(&collection).await?, server_id.parse::<u32>())
        else {
            return Ok(reply(status::CONVERSION_FAILED));
        };
        let mut opts = options.map(parse_options).unwrap_or_default();
        if opts.body_prefs.is_empty() {
            opts = self.remembered_options(&collection).await?;
        }
        let msg = match self.session().await {
            Ok(session) => session.fetch(&mailbox, &[uid]).await.map(|mut v| v.pop()),
            Err(e) => Err(e),
        };
        match msg {
            Ok(Some(msg)) => {
                let zone = self
                    .backends
                    .dav
                    .map_or_else(crate::tz::Zone::utc, crate::dav::DavStore::zone);
                let render = Rendering {
                    prefs: &opts.body_prefs,
                    ios: Rendering::is_ios(&self.ctx.device_type),
                    collection_id: &collection,
                    meetings: Some(crate::mail::Meetings::new(
                        self.ctx,
                        &zone,
                        &opts.body_prefs,
                    )),
                };
                let mut props = el(io::PROPERTIES);
                props.children = mail::application_data(&msg, render).children;
                Ok(reply(status::SUCCESS).with(props))
            }
            Ok(None) => Ok(reply(status::CONVERSION_FAILED)),
            Err(e) => {
                tracing::error!(user = %self.ctx.device.user, "ItemOperations fetch: {e}");
                Ok(reply(status::SERVER_ERROR))
            }
        }
    }

    async fn remembered_options(&mut self, collection: &str) -> Result<SyncOptions, HandlerError> {
        Ok(self
            .backends
            .state
            .latest_collection::<CollectionState>(&self.ctx.device, collection)
            .await?
            .map(|(_, st)| st.options)
            .unwrap_or_default())
    }

    async fn attachment(
        &mut self,
        reference: &str,
        range: Option<&str>,
    ) -> Result<Element, HandlerError> {
        let reply = |code: &str| {
            el(io::FETCH)
                .with(text(io::STATUS, code))
                .with(Element::new(asb::PAGE, asb::FILE_REFERENCE).with(reference))
        };
        let Some((collection, uid, part)) = mail::parse_file_reference(reference) else {
            return Ok(reply(status::INVALID_ATTACHMENT));
        };
        let Some(mailbox) = self.mailbox(collection).await? else {
            return Ok(reply(status::INVALID_ATTACHMENT));
        };
        let msg = match self.session().await {
            Ok(session) => session.fetch(&mailbox, &[uid]).await.map(|mut v| v.pop()),
            Err(e) => Err(e),
        };
        let msg = match msg {
            Ok(Some(m)) => m,
            Ok(None) => return Ok(reply(status::INVALID_ATTACHMENT)),
            Err(e) => {
                tracing::error!(user = %self.ctx.device.user, "attachment fetch: {e}");
                return Ok(reply(status::SERVER_ERROR));
            }
        };
        let Some((content_type, data)) = mail::attachment_content(&msg.raw, part) else {
            return Ok(reply(status::INVALID_ATTACHMENT));
        };
        let mut props = el(io::PROPERTIES);
        let slice = match range {
            None => &data[..],
            Some(r) => {
                let Some((first, last)) = parse_range(r, data.len()) else {
                    return Ok(reply(status::BYTE_RANGE_INVALID));
                };
                props = props
                    .with(text(io::RANGE, &format!("{first}-{last}")))
                    .with(text(io::TOTAL, &data.len().to_string()));
                &data[first..=last]
            }
        };
        props = props
            .with(Element::new(asb::PAGE, asb::CONTENT_TYPE).with(content_type))
            .with(el(io::DATA).with(Node::Text(STANDARD.encode(slice))));
        Ok(reply(status::SUCCESS).with(props))
    }

    async fn empty(&mut self, op: &Element) -> Result<Element, HandlerError> {
        let Some(collection) = op.child(s::PAGE, s::COLLECTION_ID).and_then(Element::text) else {
            return Ok(el(io::EMPTY_FOLDER_CONTENTS).with(text(io::STATUS, status::PROTOCOL_ERROR)));
        };
        let reply = |code: &str| {
            el(io::EMPTY_FOLDER_CONTENTS)
                .with(text(io::STATUS, code))
                .with(Element::new(s::PAGE, s::COLLECTION_ID).with(collection.as_str()))
        };
        let Some(mailbox) = self.mailbox(&collection).await? else {
            return Ok(reply(status::SERVER_ERROR));
        };
        let result = match self.session().await {
            Ok(session) => session.empty(&mailbox).await,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            tracing::error!(user = %self.ctx.device.user, %mailbox, "emptying folder: {e}");
            return Ok(reply(status::SERVER_ERROR));
        }
        // The device emptied the folder itself; it needs no Deletes.
        self.backends
            .state
            .update_collection(&self.ctx.device, &collection, |st: &mut CollectionState| {
                st.items.clear();
            })
            .await?;
        tracing::info!(user = %self.ctx.device.user, %mailbox, "folder emptied");
        Ok(reply(status::SUCCESS))
    }
}

/// Parses `first-last` (inclusive) and clamps `last` to the data; `None`
/// if the range starts beyond the data or is malformed.
fn parse_range(range: &str, len: usize) -> Option<(usize, usize)> {
    let (a, b) = range.trim().split_once('-')?;
    let first: usize = a.trim().parse().ok()?;
    let last: usize = b.trim().parse().ok()?;
    if first > last || first >= len {
        return None;
    }
    Some((first, last.min(len - 1)))
}

fn el(tag: u8) -> Element {
    Element::new(io::PAGE, tag)
}

fn text(tag: u8, value: &str) -> Element {
    Element::new(io::PAGE, tag).with(value)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use rustsync_eas::Command;
    use rustsync_eas::codepage::{
        air_sync as s, air_sync_base as asb, email as em, item_operations as io,
    };
    use rustsync_wbxml::Element;

    use super::{handle, parse_range};
    use crate::handlers::{Backends, Reply, test_context};
    use crate::imap::fake::FakeMail;
    use crate::state::StateStore;

    const MSG: &str = "From: a@example.org\r\nSubject: report\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=m\r\n\r\n--m\r\nContent-Type: text/plain\r\n\r\nsee attached\r\n\
--m\r\nContent-Type: text/csv; name=data.csv\r\nContent-Disposition: attachment; filename=data.csv\r\n\r\n\
a,b\r\n1,2\r\n--m--\r\n";

    async fn run(state: &StateStore, mail: &FakeMail, ops: Vec<Element>) -> Vec<Element> {
        let mut root = Element::new(io::PAGE, io::ITEM_OPERATIONS);
        for op in ops {
            root = root.with(op);
        }
        let backends = Backends {
            state,
            mail,
            smtp: &crate::smtp::fake::NoSubmission,
            push: &crate::push::Push::new(crate::config::PushConfig::default()),
            dav: None,
            gal: &crate::gal::Cache::default(),
            sieve: None,
        };
        let Reply::Wbxml(doc) = handle(
            &test_context(Command::ItemOperations),
            backends,
            Some(&root),
        )
        .await
        .unwrap() else {
            panic!()
        };
        rustsync_wbxml::encode(&doc).unwrap();
        assert_eq!(
            doc.child(io::PAGE, io::STATUS).unwrap().text().as_deref(),
            Some("1")
        );
        doc.child(io::PAGE, io::RESPONSE)
            .unwrap()
            .elements()
            .cloned()
            .collect()
    }

    fn fetch_ref(reference: &str, range: Option<&str>) -> Element {
        let mut f = Element::new(io::PAGE, io::FETCH)
            .with(Element::new(io::PAGE, io::STORE).with("Mailbox"))
            .with(Element::new(asb::PAGE, asb::FILE_REFERENCE).with(reference));
        if let Some(r) = range {
            f = f.with(
                Element::new(io::PAGE, io::OPTIONS).with(Element::new(io::PAGE, io::RANGE).with(r)),
            );
        }
        f
    }

    fn status(e: &Element) -> String {
        e.child(io::PAGE, io::STATUS)
            .and_then(Element::text)
            .unwrap()
    }

    #[tokio::test]
    async fn fetches_search_results_by_long_id() {
        use rustsync_eas::codepage::search as sr;
        let state = StateStore::in_memory().unwrap();
        let ids = state
            .folder_ids("nuno@example.org", vec!["INBOX".into()])
            .await
            .unwrap();
        let inbox = ids["INBOX"].to_string();
        let mail = FakeMail::with_mailboxes(&[("INBOX", None)]);
        let uid = mail.server().append("INBOX", 0, 0, MSG);
        let by_long = |id: &str| {
            Element::new(io::PAGE, io::FETCH)
                .with(Element::new(io::PAGE, io::STORE).with("Mailbox"))
                .with(Element::new(sr::PAGE, sr::LONG_ID).with(id))
        };
        let r = run(
            &state,
            &mail,
            vec![by_long(&format!("{inbox}:{uid}")), by_long("bogus")],
        )
        .await;
        assert_eq!(status(&r[0]), "1");
        let order: Vec<(u8, u8)> = r[0].elements().map(|e| (e.page, e.tag)).collect();
        assert_eq!(
            order,
            [
                (io::PAGE, io::STATUS),
                (sr::PAGE, sr::LONG_ID),
                (s::PAGE, s::CLASS),
                (io::PAGE, io::PROPERTIES)
            ]
        );
        let props = r[0].child(io::PAGE, io::PROPERTIES).unwrap();
        assert_eq!(
            props
                .child(em::PAGE, em::SUBJECT)
                .unwrap()
                .text()
                .as_deref(),
            Some("report")
        );
        assert_eq!(status(&r[1]), "14");
    }

    #[tokio::test]
    async fn fetches_attachments_messages_and_empties() {
        let state = StateStore::in_memory().unwrap();
        let ids = state
            .folder_ids("nuno@example.org", vec!["INBOX".into(), "Trash".into()])
            .await
            .unwrap();
        let (inbox, trash) = (ids["INBOX"].to_string(), ids["Trash"].to_string());
        let mail = FakeMail::with_mailboxes(&[("INBOX", None), ("Trash", None)]);
        let uid = mail.server().append("INBOX", 0, 0, MSG);
        mail.server().append("Trash", 0, 0, MSG);

        // Find the attachment's reference the way a device would: from the item.
        let fetch_msg = Element::new(io::PAGE, io::FETCH)
            .with(Element::new(io::PAGE, io::STORE).with("Mailbox"))
            .with(Element::new(s::PAGE, s::COLLECTION_ID).with(inbox.as_str()))
            .with(Element::new(s::PAGE, s::SERVER_ID).with(uid.to_string()));
        let r = run(&state, &mail, vec![fetch_msg]).await;
        assert_eq!(status(&r[0]), "1");
        let props = r[0].child(io::PAGE, io::PROPERTIES).unwrap();
        assert_eq!(
            props
                .child(em::PAGE, em::SUBJECT)
                .unwrap()
                .text()
                .as_deref(),
            Some("report")
        );
        let reference = props
            .child(asb::PAGE, asb::ATTACHMENTS)
            .and_then(|a| a.child(asb::PAGE, asb::ATTACHMENT))
            .and_then(|a| a.child(asb::PAGE, asb::FILE_REFERENCE))
            .and_then(Element::text)
            .unwrap();

        let r = run(
            &state,
            &mail,
            vec![
                fetch_ref(&reference, None),
                fetch_ref(&reference, Some("2-100")),
                fetch_ref(&reference, Some("50-60")),
                fetch_ref("nonsense", None),
                fetch_ref(&format!("{inbox}:{uid}:0"), None),
            ],
        )
        .await;
        let data = |e: &Element| {
            let p = e.child(io::PAGE, io::PROPERTIES).unwrap();
            STANDARD
                .decode(p.child(io::PAGE, io::DATA).unwrap().text().unwrap())
                .unwrap()
        };
        assert_eq!(status(&r[0]), "1");
        assert_eq!(data(&r[0]), b"a,b\r\n1,2");
        let p = r[0].child(io::PAGE, io::PROPERTIES).unwrap();
        assert_eq!(
            p.child(asb::PAGE, asb::CONTENT_TYPE)
                .unwrap()
                .text()
                .as_deref(),
            Some("text/csv")
        );
        let p = r[1].child(io::PAGE, io::PROPERTIES).unwrap();
        assert_eq!(
            p.child(io::PAGE, io::RANGE).unwrap().text().as_deref(),
            Some("2-7")
        );
        assert_eq!(
            p.child(io::PAGE, io::TOTAL).unwrap().text().as_deref(),
            Some("8")
        );
        assert_eq!(data(&r[1]), b"b\r\n1,2");
        assert_eq!(
            [status(&r[2]), status(&r[3]), status(&r[4])],
            ["8", "15", "15"]
        );

        let empty = Element::new(io::PAGE, io::EMPTY_FOLDER_CONTENTS)
            .with(Element::new(s::PAGE, s::COLLECTION_ID).with(trash.as_str()));
        let r = run(&state, &mail, vec![empty]).await;
        assert_eq!(status(&r[0]), "1");
        assert!(mail.server().folders["Trash"].messages.is_empty());
        assert_eq!(mail.server().folders["INBOX"].messages.len(), 1);
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("0-9", 5), Some((0, 4)));
        assert_eq!(parse_range("5-9", 5), None);
        assert_eq!(parse_range("3-1", 5), None);
        assert_eq!(parse_range("x", 5), None);
    }
}
