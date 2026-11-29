# Roadmap

Full plan with rationale: https://claude.ai/artifact/Jxn9v2CEKzDZ8VLKwQJvif

1. **Groundwork**: workspace, CI, licence, WBXML codec, fuzzing. *(PR #2)*
2. **Protocol core** *(in progress)*: HTTP endpoint, OPTIONS, Autodiscover, Basic auth via IMAP LOGIN,
   EAS code pages, Provision, FolderSync, state store. Done: everything except Autodiscover
   (HTTP and auth in PR #3, Provision and state in PR #4, FolderSync in the next PR).
3. **Email** *(in progress)*: Sync for mail, body preferences, ItemOperations, MoveItems, flags,
   SendMail, SmartReply, SmartForward. Done: Sync for mail with body preferences, flags
   and deletes; attachments, ItemOperations (attachment and item fetch, empty folder),
   MoveItems, GetItemEstimate. Next: SendMail, SmartReply and SmartForward.
4. **Push**: Ping on IMAP IDLE, heartbeat, loop detection. Benchmark against Z-Push.
5. **Contacts and calendar**: CardDAV and CalDAV sync, recurrence, time zones,
   MeetingResponse.
6. **Extras**: Search, Settings, Find (16.1).
7. **Deployment**: ISPConfig vhost snippet, systemd unit, fail2ban filter, install guide.
