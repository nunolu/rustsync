//! The Global Address List: recipient lookup for Search and Find.
//!
//! Z-Push 2.7.7 searches one configured CardDAV collection
//! (`backend/carddav/carddav.php`, `GetGALSearchResults`, with the field
//! mapping used here). rustsync searches the user's own address books plus
//! the shared ones in `[dav] gal`: an ISPConfig server hosts unrelated
//! domains, so there is no server-wide directory to offer.
//!
//! Matching follows ambiguous name resolution (MS-ASCMD 2.2.1.2): every
//! word of the query must be the start of a word of the display name,
//! first or last name, alias, or an email address. Results are sorted by
//! display name.
//!
//! Address books are read whole and kept in memory by their ctag, so a
//! search while the user types costs one PROPFIND per address book.
//! Pictures are not kept; they are fetched for the results that need one.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use rustsync_eas::codepage::{contacts as c, contacts2 as c2};

use crate::dav::{Collection, DavError, DavStore, Kind, Login};
use crate::search::Range;

/// Most address books kept in memory (all users together).
const MAX_BOOKS: usize = 256;
/// Most entries read from one address book.
const MAX_ENTRIES: usize = 20_000;
/// Shortest query searched; shorter ones find nothing (the user is still
/// typing). Z-Push waits for 5 characters.
pub const MIN_QUERY: usize = 3;
/// Longest query read.
const MAX_QUERY: usize = 256;

/// One person in the address list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
    /// Display name.
    pub display_name: String,
    /// First name.
    pub first_name: String,
    /// Last name.
    pub last_name: String,
    /// Main email address (may be empty).
    pub email: String,
    /// All email addresses, for matching.
    emails: Vec<String>,
    /// Business phone.
    pub phone: Option<String>,
    /// Home phone.
    pub home_phone: Option<String>,
    /// Mobile phone.
    pub mobile_phone: Option<String>,
    /// Company.
    pub company: Option<String>,
    /// Job title.
    pub title: Option<String>,
    /// Office (the department, as Z-Push maps it).
    pub office: Option<String>,
    /// Alias (nickname).
    pub alias: Option<String>,
    /// The vCard, for fetching its picture.
    pub href: String,
    /// The address book it is in.
    pub book: String,
    /// Whether the vCard has a picture.
    pub has_picture: bool,
}

impl Entry {
    /// Builds an entry from a vCard; `None` if it is not one.
    #[must_use]
    pub fn from_vcard(book: &str, href: &str, data: &str) -> Option<Self> {
        let card = crate::vobject::parse(data).ok()?;
        if !card.name.eq_ignore_ascii_case("VCARD") {
            return None;
        }
        let ct = crate::contact::from_vcard(&card).contact;
        let get = |page: u8, tag: u8| {
            ct.fields
                .iter()
                .find(|((p, t), _)| *p == page && *t == tag)
                .map(|(_, v)| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let emails: Vec<String> = [c::EMAIL1_ADDRESS, c::EMAIL2_ADDRESS, c::EMAIL3_ADDRESS]
            .into_iter()
            .filter_map(|t| get(c::PAGE, t))
            .collect();
        let first_name = get(c::PAGE, c::FIRST_NAME).unwrap_or_default();
        let last_name = get(c::PAGE, c::LAST_NAME).unwrap_or_default();
        let email = emails.first().cloned().unwrap_or_default();
        let display_name = get(c::PAGE, c::FILE_AS)
            .or_else(|| {
                let parts: Vec<String> = [
                    Some(first_name.clone()),
                    get(c::PAGE, c::MIDDLE_NAME),
                    Some(last_name.clone()),
                ]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect();
                (!parts.is_empty()).then(|| parts.join(" "))
            })
            .unwrap_or_else(|| email.clone());
        Some(Self {
            display_name,
            first_name,
            last_name,
            email,
            emails,
            phone: get(c::PAGE, c::BUSINESS_PHONE_NUMBER),
            home_phone: get(c::PAGE, c::HOME_PHONE_NUMBER),
            mobile_phone: get(c::PAGE, c::MOBILE_PHONE_NUMBER),
            company: get(c::PAGE, c::COMPANY_NAME),
            title: get(c::PAGE, c::JOB_TITLE),
            office: get(c::PAGE, c::DEPARTMENT),
            alias: get(c2::PAGE, c2::NICK_NAME),
            href: href.to_owned(),
            book: book.to_owned(),
            has_picture: ct.picture.is_some(),
        })
    }

    /// Whether every word of the query starts a word of the entry's names
    /// or one of its addresses.
    #[must_use]
    pub fn matches(&self, words: &[String]) -> bool {
        let mut hay: Vec<String> = [&self.display_name, &self.first_name, &self.last_name]
            .into_iter()
            .chain(self.alias.as_ref())
            .flat_map(|s| s.split(|c: char| c.is_whitespace() || c == ',' || c == '-'))
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        for e in &self.emails {
            let e = e.to_lowercase();
            if let Some((local, _)) = e.split_once('@') {
                hay.extend(local.split(['.', '_', '-']).map(str::to_owned));
            }
            hay.push(e);
        }
        words
            .iter()
            .all(|w| hay.iter().any(|h| h.starts_with(w.as_str())))
    }
}

/// Splits a query into lower-case words; `<` and `>` (from a pasted
/// `Name <address>`) and trailing dots are dropped.
#[must_use]
pub fn query_words(query: &str) -> Vec<String> {
    query
        .chars()
        .take(MAX_QUERY)
        .filter(|c| *c != '<' && *c != '>' && *c != '"')
        .collect::<String>()
        .split(|c: char| c.is_whitespace() || c == ',')
        .map(|w| w.trim_end_matches('.').to_lowercase())
        .filter(|w| !w.is_empty())
        .take(8)
        .collect()
}

/// An address book as read, by ctag.
#[derive(Debug)]
struct Book {
    ctag: String,
    entries: Arc<Vec<Entry>>,
    used: u64,
}

/// Address books in memory, shared by all requests.
#[derive(Debug, Default)]
pub struct Cache {
    inner: Mutex<CacheInner>,
}

#[derive(Debug, Default)]
struct CacheInner {
    books: HashMap<(String, String), Book>,
    clock: u64,
}

impl Cache {
    fn get(&self, user: &str, href: &str, ctag: &str) -> Option<Arc<Vec<Entry>>> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.clock += 1;
        let now = inner.clock;
        let book = inner.books.get_mut(&(user.to_owned(), href.to_owned()))?;
        if book.ctag != ctag {
            return None;
        }
        book.used = now;
        Some(Arc::clone(&book.entries))
    }

    fn put(&self, user: &str, href: &str, ctag: String, entries: Arc<Vec<Entry>>) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.clock += 1;
        let stamp = inner.clock;
        let key = (user.to_owned(), href.to_owned());
        if inner.books.len() >= MAX_BOOKS
            && !inner.books.contains_key(&key)
            && let Some(oldest) = inner
                .books
                .iter()
                .min_by_key(|(_, b)| b.used)
                .map(|(k, _)| k.clone())
        {
            inner.books.remove(&oldest);
        }
        inner.books.insert(
            key,
            Book {
                ctag,
                entries,
                used: stamp,
            },
        );
    }

    /// How many address books are held (for tests).
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .books
            .len()
    }

    /// Whether no address book is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// What a GAL search found.
#[derive(Debug, Clone, Default)]
pub struct Found {
    /// How many entries matched.
    pub total: usize,
    /// The entries inside the requested range.
    pub entries: Vec<Entry>,
}

/// Searches the user's address books and the shared ones.
///
/// # Errors
///
/// Returns [`DavError`] if the user's address books cannot be listed.
/// A shared address book that fails is skipped.
pub async fn search(
    dav: &dyn DavStore,
    cache: &Cache,
    login: Login<'_>,
    query: &str,
    range: Range,
) -> Result<Found, DavError> {
    let words = query_words(query);
    if words.iter().map(|w| w.chars().count()).sum::<usize>() < MIN_QUERY {
        return Ok(Found::default());
    }
    let mut books: Vec<Collection> = dav
        .collections(login)
        .await?
        .into_iter()
        .filter(|c| c.kind == Kind::Contacts)
        .collect();
    for href in dav.gal_collections() {
        if !books.iter().any(|b| b.href == href) {
            books.push(Collection {
                name: href.clone(),
                href,
                kind: Kind::Contacts,
            });
        }
    }
    let mut hits: Vec<Entry> = Vec::new();
    for book in &books {
        match entries(dav, cache, login, book).await {
            Ok(list) => hits.extend(list.iter().filter(|e| e.matches(&words)).cloned()),
            Err(e) => {
                tracing::warn!(user = login.user, book = %book.href, "GAL search: {e}");
            }
        }
    }
    hits.sort_by(|a, b| {
        a.display_name
            .to_lowercase()
            .cmp(&b.display_name.to_lowercase())
            .then_with(|| a.email.cmp(&b.email))
    });
    // The same person in two address books is listed once.
    hits.dedup_by(|a, b| {
        !a.email.is_empty()
            && a.email.eq_ignore_ascii_case(&b.email)
            && a.display_name == b.display_name
    });
    Ok(Found {
        total: hits.len(),
        entries: range.slice(&hits).to_vec(),
    })
}

/// The entries of one address book, from the cache when its ctag still
/// matches.
async fn entries(
    dav: &dyn DavStore,
    cache: &Cache,
    login: Login<'_>,
    book: &Collection,
) -> Result<Arc<Vec<Entry>>, DavError> {
    let ctag = dav.ctag(login, &book.href).await?;
    if let Some(tag) = &ctag
        && let Some(hit) = cache.get(login.user, &book.href, tag)
    {
        return Ok(hit);
    }
    let mut hrefs: Vec<String> = dav
        .list(login, book, None)
        .await?
        .into_iter()
        .map(|r| r.href)
        .collect();
    hrefs.truncate(MAX_ENTRIES);
    let list: Vec<Entry> = dav
        .fetch(login, book, &hrefs)
        .await?
        .iter()
        .filter_map(|o| Entry::from_vcard(&book.href, &o.href, &o.data))
        .collect();
    let list = Arc::new(list);
    if let Some(tag) = ctag {
        cache.put(login.user, &book.href, tag, Arc::clone(&list));
    }
    Ok(list)
}

/// The picture of an entry, base64; `None` if it has none or it cannot
/// be read.
pub async fn picture(dav: &dyn DavStore, login: Login<'_>, entry: &Entry) -> Option<String> {
    if !entry.has_picture {
        return None;
    }
    let book = Collection {
        href: entry.book.clone(),
        name: String::new(),
        kind: Kind::Contacts,
    };
    let objects = dav
        .fetch(login, &book, std::slice::from_ref(&entry.href))
        .await
        .ok()?;
    let card = crate::vobject::parse(&objects.first()?.data).ok()?;
    crate::contact::from_vcard(&card).contact.picture
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{Cache, Entry, query_words, search};
    use crate::dav::fake::FakeDav;
    use crate::dav::{DavStore, Login};
    use crate::search::Range;

    const ANNA: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:a\r\nFN:Anna Almeida\r\n\
        N:Almeida;Anna;;;\r\nEMAIL:anna.almeida@example.org\r\nORG:Akki;Sales\r\n\
        TEL;TYPE=CELL:+352 1\r\nNICKNAME:Ani\r\nEND:VCARD\r\n";
    const BRUNO: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:b\r\nN:Costa;Bruno;;;\r\n\
        EMAIL:bc@example.org\r\nEND:VCARD\r\n";

    fn login() -> Login<'static> {
        Login {
            user: "u",
            password: "p",
        }
    }

    #[test]
    fn entry_fields() {
        let e = Entry::from_vcard("/b/", "/b/a.vcf", ANNA).unwrap();
        assert_eq!(e.display_name, "Anna Almeida");
        assert_eq!(e.first_name, "Anna");
        assert_eq!(e.last_name, "Almeida");
        assert_eq!(e.email, "anna.almeida@example.org");
        assert_eq!(e.company.as_deref(), Some("Akki"));
        assert_eq!(e.office.as_deref(), Some("Sales"));
        assert_eq!(e.mobile_phone.as_deref(), Some("+352 1"));
        assert_eq!(e.alias.as_deref(), Some("Ani"));
        let b = Entry::from_vcard("/b/", "/b/b.vcf", BRUNO).unwrap();
        assert_eq!(b.display_name, "Bruno Costa", "no FN: built from N");
        assert!(Entry::from_vcard("/b/", "/x", "BEGIN:VEVENT\r\nEND:VEVENT\r\n").is_none());
    }

    #[test]
    fn prefix_matching() {
        let e = Entry::from_vcard("/b/", "/b/a.vcf", ANNA).unwrap();
        for q in [
            "anna",
            "Ann Alm",
            "almeida",
            "ani",
            "anna.al",
            "anna.almeida@ex",
            "\"Anna A.\"",
        ] {
            assert!(e.matches(&query_words(q)), "{q}");
        }
        for q in ["nna", "anna costa", "example"] {
            assert!(!e.matches(&query_words(q)), "{q}");
        }
        assert_eq!(query_words("Anna <anna@x>"), ["anna", "anna@x"]);
    }

    #[tokio::test]
    async fn searches_own_and_shared_books_with_cache() {
        let dav = FakeDav::with_addressbook();
        dav.server().store("/u/contacts/a.vcf", ANNA);
        dav.server().store("/u/contacts/b.vcf", BRUNO);
        dav.server().gal.push("/shared/gal/".into());
        dav.server().store(
            "/shared/gal/c.vcf",
            &BRUNO
                .replace("Costa", "Correia")
                .replace("bc@", "bcorreia@"),
        );
        let cache = Cache::default();
        let found = search(&dav, &cache, login(), "bru", Range::DEFAULT)
            .await
            .unwrap();
        let names: Vec<&str> = found
            .entries
            .iter()
            .map(|e| e.display_name.as_str())
            .collect();
        assert_eq!(names, ["Bruno Correia", "Bruno Costa"]);
        assert_eq!(found.total, 2);
        assert_eq!(cache.len(), 2);

        // Unchanged books come from the cache: no FETCH.
        dav.server().log.clear();
        let found = search(&dav, &cache, login(), "anna", Range::DEFAULT)
            .await
            .unwrap();
        assert_eq!(found.total, 1);
        assert!(!dav.server().log.iter().any(|l| l.starts_with("FETCH")));

        // A change is seen.
        dav.server()
            .store("/u/contacts/d.vcf", &ANNA.replace("Anna", "Annabel"));
        let found = search(&dav, &cache, login(), "anna", Range::DEFAULT)
            .await
            .unwrap();
        assert_eq!(found.total, 2);

        // Too short: nothing, and no requests.
        dav.server().log.clear();
        let found = search(&dav, &cache, login(), "an", Range::DEFAULT)
            .await
            .unwrap();
        assert_eq!(found.total, 0);
        assert_eq!(dav.server().log, [] as [String; 0]);

        // Paging.
        let found = search(&dav, &cache, login(), "bru", Range { first: 1, last: 5 })
            .await
            .unwrap();
        assert_eq!(found.total, 2);
        assert_eq!(found.entries.len(), 1);
        assert_eq!(found.entries[0].display_name, "Bruno Costa");
        assert_eq!(dav.gal_collections().len(), 1);
    }
}
