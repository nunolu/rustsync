//! Push benchmark client: many devices holding a Ping at once.
//!
//! Every simulated device provisions, runs FolderSync and syncs its INBOX,
//! then Pings in a loop as a phone does (Sync after Status 2). Once all
//! devices wait, the tool can deliver mail to some users over IMAP and
//! measure how long the Ping takes to answer. It speaks plain HTTP, so it
//! runs against rustsync or against Z-Push behind nginx alike.
//!
//! ```sh
//! cargo run --release --example push_bench -- \
//!     --url 127.0.0.1:8080 --users 100 --devices 2 --heartbeat 900 \
//!     --imap 127.0.0.1:1143 --wake 20 --hold 120
//! ```
//!
//! Users are `user<N>@example.org` with password `pw<N>`, as created by
//! `tools/test-dovecot.sh` (raise its user count for large runs).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    missing_docs
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use rustsync::config::{ImapConfig, ImapSecurity};
use rustsync::imap::{Flags, ImapConnector, MailStore};
use rustsync_eas::codepage::{air_sync as s, folder_hierarchy as fh, ping as p, provision as pv};
use rustsync_wbxml::Element;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

struct Args {
    url: String,
    users: usize,
    devices: usize,
    heartbeat: u32,
    imap: Option<String>,
    wake: usize,
    hold: u64,
    version: String,
}

fn args() -> Args {
    let mut a = Args {
        url: "127.0.0.1:8080".into(),
        users: 10,
        devices: 1,
        heartbeat: 900,
        imap: None,
        wake: 0,
        hold: 60,
        version: "14.0".into(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let v = it.next().expect("value");
        match k.as_str() {
            "--url" => a.url = v,
            "--users" => a.users = v.parse().unwrap(),
            "--devices" => a.devices = v.parse().unwrap(),
            "--heartbeat" => a.heartbeat = v.parse().unwrap(),
            "--imap" => a.imap = Some(v),
            "--wake" => a.wake = v.parse().unwrap(),
            "--hold" => a.hold = v.parse().unwrap(),
            "--version" => a.version = v,
            _ => panic!("unknown option {k}"),
        }
    }
    a
}

struct Device {
    url: String,
    user: String,
    password: String,
    id: String,
    version: String,
    policy_key: String,
}

struct Response {
    status: u16,
    body: Vec<u8>,
}

impl Device {
    async fn post(&self, cmd: &str, doc: Option<&Element>) -> Response {
        let body = doc
            .map(|d| rustsync_wbxml::encode(d).unwrap())
            .unwrap_or_default();
        let auth = base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", self.user, self.password));
        let head = format!(
            "POST /Microsoft-Server-ActiveSync?Cmd={cmd}&User={u}&DeviceId={d}&DeviceType=iPhone HTTP/1.1\r\n\
             Host: bench\r\nAuthorization: Basic {auth}\r\nMS-ASProtocolVersion: {v}\r\n\
             X-MS-PolicyKey: {k}\r\nContent-Type: application/vnd.ms-sync.wbxml\r\n\
             User-Agent: Apple-iPhone17C1/2301.1\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n",
            u = self.user,
            d = self.id,
            v = self.version,
            k = self.policy_key,
            len = body.len()
        );
        let mut conn = TcpStream::connect(&self.url).await.unwrap();
        conn.write_all(head.as_bytes()).await.unwrap();
        conn.write_all(&body).await.unwrap();
        let mut raw = Vec::new();
        conn.read_to_end(&mut raw).await.unwrap();
        parse_http(&raw)
    }

    async fn wbxml(&self, cmd: &str, doc: Option<&Element>) -> Element {
        let r = self.post(cmd, doc).await;
        assert_eq!(r.status, 200, "{cmd} for {}: HTTP {}", self.user, r.status);
        rustsync_wbxml::decode(&r.body).unwrap()
    }

    async fn provision(&mut self) {
        let req = |key: Option<&str>| {
            let mut pol = Element::new(pv::PAGE, pv::POLICY)
                .with(Element::new(pv::PAGE, pv::POLICY_TYPE).with("MS-EAS-Provisioning-WBXML"));
            if let Some(k) = key {
                pol = pol
                    .with(Element::new(pv::PAGE, pv::POLICY_KEY).with(k))
                    .with(Element::new(pv::PAGE, pv::STATUS).with("1"));
            }
            Element::new(pv::PAGE, pv::PROVISION)
                .with(Element::new(pv::PAGE, pv::POLICIES).with(pol))
        };
        let key = |doc: &Element| {
            doc.child(pv::PAGE, pv::POLICIES)
                .and_then(|e| e.child(pv::PAGE, pv::POLICY))
                .and_then(|e| e.child(pv::PAGE, pv::POLICY_KEY))
                .and_then(Element::text)
                .unwrap()
        };
        self.policy_key = "0".into();
        let temp = key(&self.wbxml("Provision", Some(&req(None))).await);
        self.policy_key.clone_from(&temp);
        self.policy_key = key(&self.wbxml("Provision", Some(&req(Some(&temp)))).await);
    }

    async fn inbox(&self) -> String {
        let doc = Element::new(fh::PAGE, fh::FOLDER_SYNC)
            .with(Element::new(fh::PAGE, fh::SYNC_KEY).with("0"));
        let r = self.wbxml("FolderSync", Some(&doc)).await;
        r.child(fh::PAGE, fh::CHANGES)
            .unwrap()
            .elements()
            .filter(|e| e.tag == fh::ADD)
            .find(|e| {
                e.child(fh::PAGE, fh::TYPE)
                    .and_then(Element::text)
                    .as_deref()
                    == Some("2")
            })
            .and_then(|e| e.child(fh::PAGE, fh::SERVER_ID).and_then(Element::text))
            .unwrap()
    }

    /// Syncs a collection until nothing is left; returns the last key.
    async fn sync(&self, folder: &str, mut key: String) -> String {
        loop {
            let doc = Element::new(s::PAGE, s::SYNC).with(
                Element::new(s::PAGE, s::COLLECTIONS).with(
                    Element::new(s::PAGE, s::COLLECTION)
                        .with(Element::new(s::PAGE, s::SYNC_KEY).with(key.as_str()))
                        .with(Element::new(s::PAGE, s::COLLECTION_ID).with(folder))
                        .with(Element::new(s::PAGE, s::WINDOW_SIZE).with("100")),
                ),
            );
            let r = self.post("Sync", Some(&doc)).await;
            if r.body.is_empty() {
                return key;
            }
            let r = rustsync_wbxml::decode(&r.body).unwrap();
            let c = r
                .child(s::PAGE, s::COLLECTIONS)
                .and_then(|c| c.child(s::PAGE, s::COLLECTION))
                .unwrap();
            let new = c
                .child(s::PAGE, s::SYNC_KEY)
                .and_then(Element::text)
                .unwrap();
            let more = c.child(s::PAGE, s::MORE_AVAILABLE).is_some();
            let had = c.child(s::PAGE, s::COMMANDS).is_some();
            let first = key == "0";
            key = new;
            if !more && !had && !first {
                return key;
            }
        }
    }

    async fn ping(&self, folder: &str, heartbeat: u32) -> String {
        let doc = Element::new(p::PAGE, p::PING)
            .with(Element::new(p::PAGE, p::HEARTBEAT_INTERVAL).with(heartbeat.to_string()))
            .with(
                Element::new(p::PAGE, p::FOLDERS).with(
                    Element::new(p::PAGE, p::FOLDER)
                        .with(Element::new(p::PAGE, p::ID).with(folder))
                        .with(Element::new(p::PAGE, p::CLASS).with("Email")),
                ),
            );
        let r = self.wbxml("Ping", Some(&doc)).await;
        r.child(p::PAGE, p::STATUS).and_then(Element::text).unwrap()
    }
}

fn parse_http(raw: &[u8]) -> Response {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header");
    let head = String::from_utf8_lossy(&raw[..end]).to_string();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap();
    let mut body = raw[end + 4..].to_vec();
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        let mut out = Vec::new();
        let mut rest = &body[..];
        loop {
            let nl = rest.windows(2).position(|w| w == b"\r\n").unwrap();
            let size = usize::from_str_radix(
                String::from_utf8_lossy(&rest[..nl])
                    .split(';')
                    .next()
                    .unwrap()
                    .trim(),
                16,
            )
            .unwrap();
            if size == 0 {
                break;
            }
            out.extend_from_slice(&rest[nl + 2..nl + 2 + size]);
            rest = &rest[nl + 2 + size + 2..];
        }
        body = out;
    }
    Response { status, body }
}

#[tokio::main]
async fn main() {
    let a = args();
    let total = a.users * a.devices;
    let waiting = Arc::new(AtomicUsize::new(0));
    let woken: Arc<Mutex<Vec<(usize, Instant)>>> = Arc::new(Mutex::new(Vec::new()));
    let ready = Arc::new(tokio::sync::Semaphore::new(0));
    let setup_limit = Arc::new(tokio::sync::Semaphore::new(20));
    let start = Instant::now();

    for u in 1..=a.users {
        for d in 0..a.devices {
            let mut dev = Device {
                url: a.url.clone(),
                user: format!("user{u}@example.org"),
                password: format!("pw{u}"),
                id: format!("bench{u}x{d}"),
                version: a.version.clone(),
                policy_key: "0".into(),
            };
            let (waiting, woken, ready, setup_limit) = (
                waiting.clone(),
                woken.clone(),
                ready.clone(),
                setup_limit.clone(),
            );
            let heartbeat = a.heartbeat;
            tokio::spawn(async move {
                let (inbox, mut key) = {
                    let _permit = setup_limit.acquire().await.unwrap();
                    dev.provision().await;
                    let inbox = dev.inbox().await;
                    let key = dev.sync(&inbox, "0".into()).await;
                    (inbox, key)
                };
                ready.add_permits(1);
                loop {
                    waiting.fetch_add(1, Ordering::SeqCst);
                    let status = dev.ping(&inbox, heartbeat).await;
                    waiting.fetch_sub(1, Ordering::SeqCst);
                    if status == "2" {
                        woken.lock().await.push((u, Instant::now()));
                        key = dev.sync(&inbox, key).await;
                    } else if status != "1" {
                        eprintln!("{}: Ping status {status}", dev.user);
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            });
        }
    }

    let _all = ready
        .acquire_many(u32::try_from(total).unwrap())
        .await
        .unwrap();
    while waiting.load(Ordering::SeqCst) < total {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!(
        "{total} devices set up and waiting in Ping after {:.1} s",
        start.elapsed().as_secs_f64()
    );

    if a.wake > 0
        && let Some(imap) = &a.imap
    {
        // Let the server settle into its waits.
        tokio::time::sleep(Duration::from_secs(5)).await;
        let (host, port) = imap.rsplit_once(':').unwrap();
        let connector = ImapConnector::new(ImapConfig {
            host: host.into(),
            port: Some(port.parse().unwrap()),
            security: ImapSecurity::None,
        });
        let mut sent = Vec::new();
        for u in 1..=a.wake.min(a.users) {
            let (user, pw) = (format!("user{u}@example.org"), format!("pw{u}"));
            let mut sess = connector.open(&user, &pw).await.unwrap();
            let msg = format!("From: bench@example.org\r\nSubject: wake {u}\r\n\r\nhello\r\n");
            sess.append("INBOX", Flags(0), msg.as_bytes())
                .await
                .unwrap();
            sess.logout().await.unwrap();
            sent.push((u, Instant::now()));
            // Spread deliveries so each latency is measured on its own.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let got = woken.lock().await.len();
            if got >= sent.len() * a.devices || Instant::now() > deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let w = woken.lock().await;
        let mut lat: Vec<f64> = sent
            .iter()
            .flat_map(|(u, at)| {
                w.iter()
                    .filter(move |(wu, t)| wu == u && t >= at)
                    .map(move |(_, t)| t.duration_since(*at).as_secs_f64())
            })
            .collect();
        lat.sort_by(f64::total_cmp);
        if lat.is_empty() {
            println!("no Ping answered within 120 s of new mail");
        } else {
            let pct = |q: f64| lat[((lat.len() - 1) as f64 * q) as usize];
            println!(
                "new mail -> Ping answer: {} of {} devices, median {:.2} s, p90 {:.2} s, max {:.2} s",
                lat.len(),
                sent.len() * a.devices,
                pct(0.5),
                pct(0.9),
                pct(1.0)
            );
        }
    }

    println!("holding for {} s (measure now)", a.hold);
    tokio::time::sleep(Duration::from_secs(a.hold)).await;
    println!("done; {} devices waiting", waiting.load(Ordering::SeqCst));
}
