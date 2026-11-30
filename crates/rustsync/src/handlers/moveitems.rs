//! MoveItems (MS-ASCMD 2.2.1.12).
//!
//! Ported from Z-Push 2.7.7 `lib/request/moveitems.php` and
//! `backend/imap/imap.php` (`MoveMessage`):
//!
//! - Each Move is answered with SrcMsgId, Status and DstMsgId, in that
//!   order. DstMsgId is the new ServerId, or the SrcMsgId when the new one
//!   is unknown.
//! - The source folder must have been synced (Status 1 otherwise).
//! - The device already moved the item, so the source state forgets it and
//!   a synced destination state learns it. Neither folder's next Sync sends
//!   the move back as a Delete and an Add.

use rustsync_eas::codepage::move_items as mv;
use rustsync_wbxml::Element;

use super::sync::CollectionState;
use super::{Backends, Context, HandlerError, Reply};
use crate::imap::{Flags, ImapError, MailSession, Moved};

/// MoveItems `Status` values (MS-ASCMD 2.2.3.177.9).
mod status {
    pub const INVALID_SOURCE: &str = "1";
    pub const INVALID_DESTINATION: &str = "2";
    pub const SUCCESS: &str = "3";
    pub const SAME_FOLDER: &str = "4";
    pub const CANNOT_MOVE: &str = "5";
}

/// One requested move.
#[derive(Debug, Default)]
struct Move {
    src_msg: String,
    src_folder: String,
    dst_folder: String,
}

/// Handles a MoveItems request.
///
/// # Errors
///
/// Returns [`HandlerError::State`] if the state store fails.
pub async fn handle(
    ctx: &Context,
    backends: Backends<'_>,
    body: Option<&Element>,
) -> Result<Reply, HandlerError> {
    let Some(root) = body.filter(|r| r.page == mv::PAGE && r.tag == mv::MOVES) else {
        return Err(HandlerError::BadRequest("MoveItems without Moves"));
    };
    let moves: Vec<Move> = root
        .elements()
        .filter(|e| e.page == mv::PAGE && e.tag == mv::MOVE)
        .map(|e| {
            let field = |t| {
                e.child(mv::PAGE, t)
                    .and_then(Element::text)
                    .unwrap_or_default()
            };
            Move {
                src_msg: field(mv::SRC_MSG_ID),
                src_folder: field(mv::SRC_FLD_ID),
                dst_folder: field(mv::DST_FLD_ID),
            }
        })
        .collect();

    let mut run = Run {
        ctx,
        backends,
        session: None,
    };
    let mut reply = el(mv::MOVES);
    for m in &moves {
        let (code, dst) = run.one(m).await?;
        reply = reply.with(
            el(mv::RESPONSE)
                .with(text(mv::SRC_MSG_ID, &m.src_msg))
                .with(text(mv::STATUS, code))
                .with(text(mv::DST_MSG_ID, dst.as_deref().unwrap_or(&m.src_msg))),
        );
    }
    if let Some(session) = run.session.take() {
        let _ = session.logout().await;
    }
    Ok(Reply::Wbxml(reply))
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

    /// Moves one item: the status and, on success, the new ServerId.
    async fn one(&mut self, m: &Move) -> Result<(&'static str, Option<String>), HandlerError> {
        let state = self.backends.state;
        let device = &self.ctx.device;
        let Some(src) = state.mailbox_name(&device.user, &m.src_folder).await? else {
            return Ok((status::INVALID_SOURCE, None));
        };
        let synced = state
            .latest_collection::<CollectionState>(device, &m.src_folder)
            .await?;
        let Some((_, src_state)) = synced.filter(|(_, st)| st.uid_validity != 0) else {
            tracing::info!(user = %device.user, folder = %m.src_folder, "move from unsynced folder");
            return Ok((status::INVALID_SOURCE, None));
        };
        let Ok(uid) = m.src_msg.parse::<u32>() else {
            return Ok((status::INVALID_SOURCE, None));
        };
        let Some(dst) = state.mailbox_name(&device.user, &m.dst_folder).await? else {
            return Ok((status::INVALID_DESTINATION, None));
        };
        if src == dst {
            return Ok((status::SAME_FOLDER, None));
        }

        let moved = match self.session().await {
            Ok(session) => session.move_message(&src, uid, &dst).await,
            Err(e) => Err(e),
        };
        let new_uid = match moved {
            Ok(Moved::To(new_uid)) => new_uid,
            Ok(Moved::NotFound) => return Ok((status::INVALID_SOURCE, None)),
            Err(e) => {
                tracing::error!(user = %device.user, %src, %dst, "moving message: {e}");
                return Ok((status::CANNOT_MOVE, None));
            }
        };
        tracing::info!(user = %device.user, %src, %dst, uid, ?new_uid, "message moved");

        let flags = src_state.items.get(&uid).copied().unwrap_or(Flags(0));
        state
            .update_collection(device, &m.src_folder, move |st: &mut CollectionState| {
                st.items.remove(&uid);
            })
            .await?;
        if let Some(new_uid) = new_uid {
            state
                .update_collection(device, &m.dst_folder, move |st: &mut CollectionState| {
                    if st.uid_validity != 0 {
                        st.items.insert(new_uid, flags);
                    }
                })
                .await?;
        }
        Ok((status::SUCCESS, new_uid.map(|u| u.to_string())))
    }
}

fn el(tag: u8) -> Element {
    Element::new(mv::PAGE, tag)
}

fn text(tag: u8, value: &str) -> Element {
    Element::new(mv::PAGE, tag).with(value)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use rustsync_eas::Command;
    use rustsync_eas::codepage::move_items as mv;
    use rustsync_wbxml::Element;

    use super::handle;
    use crate::handlers::sync::CollectionState;
    use crate::handlers::{Backends, Reply, test_context};
    use crate::imap::Flags;
    use crate::imap::fake::FakeMail;
    use crate::state::StateStore;

    const MSG: &str = "From: a@example.org\r\nSubject: hi\r\n\r\nbody\r\n";

    fn mv_req(src_msg: &str, src: &str, dst: &str) -> Element {
        Element::new(mv::PAGE, mv::MOVE)
            .with(Element::new(mv::PAGE, mv::SRC_MSG_ID).with(src_msg))
            .with(Element::new(mv::PAGE, mv::SRC_FLD_ID).with(src))
            .with(Element::new(mv::PAGE, mv::DST_FLD_ID).with(dst))
    }

    async fn run(state: &StateStore, mail: &FakeMail, moves: Vec<Element>) -> Vec<[String; 3]> {
        let mut root = Element::new(mv::PAGE, mv::MOVES);
        for m in moves {
            root = root.with(m);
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
        let Reply::Wbxml(doc) = handle(&test_context(Command::MoveItems), backends, Some(&root))
            .await
            .unwrap()
        else {
            panic!()
        };
        let bytes = rustsync_wbxml::encode(&doc).unwrap();
        assert_eq!(rustsync_wbxml::decode(&bytes).unwrap(), doc);
        doc.elements()
            .map(|r| {
                let tags: Vec<u8> = r.elements().map(|e| e.tag).collect();
                assert_eq!(tags, [mv::SRC_MSG_ID, mv::STATUS, mv::DST_MSG_ID]);
                let f = |t| r.child(mv::PAGE, t).and_then(Element::text).unwrap();
                [f(mv::SRC_MSG_ID), f(mv::STATUS), f(mv::DST_MSG_ID)]
            })
            .collect()
    }

    fn synced(items: &[(u32, u8)]) -> CollectionState {
        CollectionState {
            uid_validity: 1,
            items: items.iter().map(|(u, f)| (*u, Flags(*f))).collect(),
            ..CollectionState::default()
        }
    }

    #[tokio::test]
    async fn moves_and_updates_both_states() {
        let state = StateStore::in_memory().unwrap();
        let user = "nuno@example.org";
        let ids = state
            .folder_ids(user, vec!["INBOX".into(), "Archive".into(), "Other".into()])
            .await
            .unwrap();
        let (inbox, archive, other) = (
            ids["INBOX"].to_string(),
            ids["Archive"].to_string(),
            ids["Other"].to_string(),
        );
        let mail = FakeMail::with_mailboxes(&[("INBOX", None), ("Archive", None), ("Other", None)]);
        let a = mail.server().append("INBOX", 0, Flags::SEEN, MSG);
        let b = mail.server().append("INBOX", 0, 0, MSG);
        mail.server().append("Archive", 0, 0, MSG);

        let device = test_context(Command::MoveItems).device;
        state
            .set_collection(&device, &inbox, 1, &synced(&[(a, Flags::SEEN), (b, 0)]))
            .await
            .unwrap();
        state
            .set_collection(&device, &archive, 1, &synced(&[(1, 0)]))
            .await
            .unwrap();

        let r = run(
            &state,
            &mail,
            vec![
                mv_req(&a.to_string(), &inbox, &archive),
                mv_req(&b.to_string(), &inbox, &other),
                mv_req("999", &inbox, &archive),
                mv_req(&a.to_string(), &inbox, &inbox),
                mv_req(&a.to_string(), &inbox, "nope"),
                mv_req(&a.to_string(), &other, &inbox),
            ],
        )
        .await;
        assert_eq!(r[0][1], "3");
        assert_eq!(r[0][2], "2", "next UID in Archive");
        assert_eq!(r[1][1], "3");
        let statuses: Vec<&str> = r[2..].iter().map(|x| x[1].as_str()).collect();
        assert_eq!(statuses, ["1", "4", "2", "1"]);
        assert_eq!(r[2][2], "999", "DstMsgId falls back to SrcMsgId");

        assert!(mail.server().folders["INBOX"].messages.is_empty());
        assert_eq!(mail.server().folders["Archive"].messages.len(), 2);
        let (_, st) = state
            .latest_collection::<CollectionState>(&device, &inbox)
            .await
            .unwrap()
            .unwrap();
        assert!(st.items.is_empty());
        let (_, st) = state
            .latest_collection::<CollectionState>(&device, &archive)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st.items.get(&2), Some(&Flags(Flags::SEEN)));
        // Other was never synced: no state is invented for it.
        assert!(
            state
                .latest_collection::<CollectionState>(&device, &other)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn imap_failure_cannot_move() {
        let state = StateStore::in_memory().unwrap();
        let ids = state
            .folder_ids("nuno@example.org", vec!["INBOX".into(), "Archive".into()])
            .await
            .unwrap();
        let (inbox, archive) = (ids["INBOX"].to_string(), ids["Archive"].to_string());
        let device = test_context(Command::MoveItems).device;
        state
            .set_collection(&device, &inbox, 1, &synced(&[(1, 0)]))
            .await
            .unwrap();
        let mail = FakeMail::with_mailboxes(&[("INBOX", None), ("Archive", None)]);
        mail.server().down = true;
        let r = run(&state, &mail, vec![mv_req("1", &inbox, &archive)]).await;
        assert_eq!(r[0][1], "5");
    }
}
