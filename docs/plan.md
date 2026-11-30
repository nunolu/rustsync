# Roadmap

Full plan with rationale: https://claude.ai/artifact/Jxn9v2CEKzDZ8VLKwQJvif

1. **Groundwork**: workspace, CI, licence, WBXML codec, fuzzing. *(PR #2)*
2. **Protocol core** *(done)*: HTTP endpoint, OPTIONS, Autodiscover, Basic auth via IMAP LOGIN,
   EAS code pages, Provision, FolderSync, state store. Done (HTTP and auth in PR #3,
   Provision and state in PR #4, FolderSync in the next PR; Autodiscover in phase 7).
3. **Email** *(done)*: Sync for mail, body preferences, ItemOperations, MoveItems, flags,
   SendMail, SmartReply, SmartForward. Done: Sync for mail with body preferences, flags
   and deletes; attachments, ItemOperations (attachment and item fetch, empty folder),
   MoveItems, GetItemEstimate; SendMail, SmartReply and SmartForward through Postfix
   submission (587, STARTTLS, the user's own SMTP AUTH), with Save in Sent and ClientId
   de-duplication. Email is feature-complete for day one; next is phase 4.
4. **Push** *(done)*: Ping on IMAP IDLE, heartbeat, loop detection. Benchmark against Z-Push.
   Done: auth cache (PR #9); Ping on IMAP NOTIFY (one IDLE connection per waiting device
   watching all its folders; STATUS polling where NOTIFY is missing), heartbeat bounds,
   saved Ping parameters, newer Ping ends the older one, SIGTERM ends waiting Pings (PR #10);
   long-poll Sync (Wait, HeartbeatInterval), empty and Partial Sync from the cached request;
   loop detection (broken-message skipping, Ping/Sync/FolderSync process loops) (PR #11);
   benchmark against Z-Push 2.7.7 ([benchmark.md](benchmark.md)): about a tenth of the
   memory per waiting device, no CPU while waiting, new mail in 0.5 s instead of up to 30 s.
5. **Contacts and calendar** *(done)*: CardDAV and CalDAV sync, recurrence, time zones,
   MeetingResponse. Done: contacts. A DAV client for Radicale (discovery from
   `current-user-principal`, a default address book for users who have none, ctag,
   ETag listings, multiget, conditional PUT/DELETE); vCard 2.1/3.0/4.0 parsing with
   limits; address books as Contacts folders; Sync both ways, with device changes
   merged into the stored vCard so other clients' data survives; GetItemEstimate;
   Ping and long-poll Sync poll address books (`[dav] poll_interval`) (PR #13).
   Calendar and tasks: VEVENT/VTODO ↔ Calendar/Tasks with time zones (TZID, VTIMEZONE,
   Windows names ↔ the TimeZone blob, matched against the IANA database), recurrence
   (RRULE ↔ Recurrence, last-week rules kept), exceptions (EXDATE, RECURRENCE-ID),
   attendees, reminders and FilterType ranges; the 16.x rules Z-Push lacks (date-only
   all-day items, airsyncbase Location, InstanceId changes and deletes, server UIDs,
   ClientUid de-duplication, ghosted Changes); a default calendar for users who have
   none (PR #14). Meetings: invitations in mail get their meeting message class and
   `MeetingRequest` (GlobalObjId in the vCal-Uid form, calendar:UID in 16.x);
   MeetingResponse from mail or from the calendar stores the user's answer in the
   default calendar (the invitation mail is kept); 16.x sends the reply to the
   organizer (SendResponse) and the organizer's REQUEST/CANCEL messages to attendees.
6. **Extras** *(done)*: Search, Settings, Find (16.1). Done: Search for mail (IMAP
   SEARCH in the chosen folders, their subfolders or all of them, words and phrases, date
   limits, newest first, paging; LongId accepted by ItemOperations, SmartReply/SmartForward
   and MeetingResponse) and for the address list (the user's address books plus shared ones
   from `[dav] gal`, prefix matching, held in memory by ctag, pictures within MaxSize and
   MaxPictures) (PR #16). Settings: UserInformation, DeviceInformation, DevicePassword
   (refused), RightsManagementInformation (disabled), and out of office as a vacation rule in
   the user's active Sieve script over ManageSieve (`[sieve]`), placed after its `require`
   lines so Roundcube's filters keep working; ISPConfig's own scripts are untouched (PR #17). Find (16.1): mailbox with KQL FreeText
   (`from:`, `to:`, `subject:`, `body:`, words, phrases) in a folder or all of them, and the
   address list as in Search, with Range, Total and the Find properties (PR #18).
7. **Deployment** *(in progress)*: ISPConfig vhost snippet, systemd unit, fail2ban filter, install guide.
   Done: [install.md](install.md) and `deploy/`: Apache and nginx directives for the ISPConfig
   site (proxy timeout above the longest heartbeat), a hardened systemd unit, a fail2ban
   filter that bans only the address the proxy saw (checked in CI), the inotify sysctl,
   Radicale 3.9 with Dovecot IMAP login, login cache and per-domain shared address lists,
   RCMCardDAV and Kolab calendar settings for Roundcube; `--check-config`; plain log
   lines under systemd (PR #19). Autodiscover: the POX mobilesync request (Basic auth,
   any spelling of the path) and Autodiscover v2 JSON for Outlook, answering with
   `[autodiscover] url`; `autodiscover.<domain>` as ISPConfig alias domains.
