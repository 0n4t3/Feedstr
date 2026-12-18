//! Importing and exporting files: OPML subscription lists (to move between
//! feed readers), and full backups of everything Feedstr stores.
//!
//! Backups reuse the sync documents, and importing one merges it the same way
//! a sync does: newer changes win and nothing is deleted, so importing an old
//! backup can't undo anything.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, bail};
use quick_xml::escape::escape;
use quick_xml::events::Event;
use quick_xml::{Reader, XmlVersion};
use serde::{Deserialize, Serialize};

use crate::db::{Db, now_ms};
use crate::docs::{FeedItems, StateShard, Subscriptions};

/// The biggest file that's imported, so a wrong pick can't use up the memory
/// (and the most a backup may take, so every backup can be imported again).
/// MainActivity.java has the same number.
pub const MAX_IMPORT_BYTES: usize = 100 << 20;

const BACKUP_FORMAT: &str = "feedstr-backup";
const BACKUP_VERSION: u32 = 1;

/// A feed listed in an OPML file.
#[derive(Debug, Default, PartialEq)]
pub struct OpmlFeed {
    pub url: String,
    pub title: String,
    pub site: String,
    /// The folder the feed is in (the innermost one, if nested); empty if none.
    pub category: String,
}

/// Every feed in an OPML file, without duplicates.
pub fn parse_opml(xml: &str) -> Result<Vec<OpmlFeed>> {
    let mut reader = Reader::from_str(xml);
    let mut feeds: Vec<OpmlFeed> = Vec::new();
    let mut seen = HashSet::new();
    let mut is_opml = false;
    // One entry per open <outline>: its name if it is a folder.
    let mut open: Vec<Option<String>> = Vec::new();
    loop {
        let event = reader.read_event().context("not a valid OPML file")?;
        let has_children = matches!(event, Event::Start(_));
        match event {
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == "opml" => is_opml = true,
            Event::End(e) if e.local_name().as_ref() == "outline" => {
                open.pop();
            }
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == "outline" => {
                let mut feed = OpmlFeed::default();
                let mut title = String::new();
                for attr in e.attributes() {
                    let attr = attr.context("not a valid OPML file")?;
                    let value = attr.normalized_value(XmlVersion::Implicit1_0)?.trim().to_string();
                    match attr.key.local_name().as_ref().to_ascii_lowercase().as_str() {
                        "xmlurl" => feed.url = value,
                        "text" => feed.title = value,
                        "title" => title = value,
                        "htmlurl" => feed.site = value,
                        _ => {}
                    }
                }
                if feed.title.is_empty() {
                    feed.title = title;
                }
                feed.title = crate::feeds::truncate(feed.title, crate::feeds::MAX_TITLE_BYTES);
                feed.category = open.iter().rev().flatten().next().cloned().unwrap_or_default();
                if has_children {
                    open.push(feed.url.is_empty().then(|| feed.title.clone()));
                }
                // A link too long to be one is left out (see feeds::MAX_LINK_BYTES).
                let fits = feed.url.len() <= crate::feeds::MAX_LINK_BYTES;
                if !feed.url.is_empty() && fits && seen.insert(feed.url.clone()) {
                    feeds.push(feed);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !is_opml {
        bail!("not an OPML file");
    }
    Ok(feeds)
}

/// An OPML file with one folder per category.
pub fn write_opml(feeds: &[OpmlFeed]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<opml version=\"2.0\">\n  <head>\n    <title>Feedstr subscriptions</title>\n  </head>\n  <body>\n",
    );
    let outline = |feed: &OpmlFeed, indent: &str| {
        let (title, url, site) = (escape(&feed.title), escape(&feed.url), escape(&feed.site));
        format!(
            "{indent}<outline type=\"rss\" text=\"{title}\" title=\"{title}\" xmlUrl=\"{url}\" htmlUrl=\"{site}\"/>\n"
        )
    };
    let mut categories: Vec<&str> = feeds.iter().map(|f| f.category.as_str()).filter(|c| !c.is_empty()).collect();
    categories.sort_by_key(|c| c.to_lowercase());
    categories.dedup();
    for category in categories {
        let name = escape(category);
        out += &format!("    <outline text=\"{name}\" title=\"{name}\">\n");
        for feed in feeds.iter().filter(|f| f.category == category) {
            out += &outline(feed, "      ");
        }
        out += "    </outline>\n";
    }
    for feed in feeds.iter().filter(|f| f.category.is_empty()) {
        out += &outline(feed, "    ");
    }
    out + "  </body>\n</opml>\n"
}

/// The subscribed feeds as an OPML file.
pub fn export_opml(db: &Db) -> Result<String> {
    let mut feeds: Vec<OpmlFeed> = db
        .all_feeds()?
        .into_iter()
        // Other feed readers can't follow Nostr feeds or nsites.
        .filter(|feed| feed.subscribed && !crate::longform::is_nostr(&feed.url) && !crate::nsite::is_nsite(&feed.url))
        .map(|feed| OpmlFeed {
            title: if feed.title.is_empty() { feed.url.clone() } else { feed.title },
            url: feed.url,
            site: feed.site,
            category: feed.category,
        })
        .collect();
    feeds.sort_by_key(|f| f.title.to_lowercase());
    Ok(write_opml(&feeds))
}

pub struct OpmlImport {
    /// Feeds that weren't subscribed before; they still need fetching.
    pub added: Vec<String>,
    pub already_subscribed: usize,
    /// Entries left out: not addresses of feeds Feedstr can fetch (`file:`, say).
    pub skipped: usize,
    /// Of `added`, the feeds on this device or its local network, going by
    /// their address: named when importing, so a file from someone else
    /// can't quietly have every device send requests into the local network.
    pub local: Vec<String>,
}

/// Whether an imported address is one Feedstr can fetch: a web, Gemini,
/// nsite or Nostr feed.
fn importable(url: &str) -> bool {
    let web = crate::html::is_web_link(url);
    web || crate::gemini::typed_url(url).is_ok() || crate::nsite::Site::parse_url(url).is_some() || {
        crate::longform::is_nostr(url) && crate::longform::parse_author(url).is_some()
    }
}

/// Subscribes to every feed in an OPML file. Its folders become categories,
/// except for feeds that already have one.
pub fn import_opml(db: &Db, xml: &str) -> Result<OpmlImport> {
    let known = db.all_feeds()?;
    let mut import = OpmlImport { added: Vec::new(), already_subscribed: 0, skipped: 0, local: Vec::new() };
    for feed in parse_opml(xml)? {
        if !importable(&feed.url) {
            import.skipped += 1;
            continue;
        }
        let existing = known.iter().find(|f| f.url == feed.url);
        if existing.is_some_and(|f| f.subscribed) {
            import.already_subscribed += 1;
        } else {
            db.set_subscribed(&feed.url, true)?;
            db.set_title_if_empty(&feed.url, &feed.title)?;
            import.added.push(feed.url.clone());
            if reqwest::Url::parse(&feed.url).is_ok_and(|url| crate::feeds::is_local_address(&url)) {
                import.local.push(feed.url.clone());
            }
        }
        if !feed.category.is_empty() && existing.is_none_or(|f| f.category.is_empty()) {
            db.set_category(&feed.url, &feed.category)?;
        }
    }
    Ok(import)
}

#[derive(Serialize, Deserialize)]
struct Backup {
    format: String,
    version: u32,
    /// Milliseconds since the epoch.
    exported_at: i64,
    subscriptions: Subscriptions,
    /// Every feed with all of its locally stored items.
    feeds: BTreeMap<String, FeedItems>,
    /// Read/favorite state of every item.
    state: StateShard,
}

impl Backup {
    /// Brings timestamps from the future back to `now` (ms). A backup is just a
    /// file, and a made-up or damaged one could otherwise carry changes that
    /// win over every later one, on all devices, or dates too large to add to.
    fn cap_times(&mut self, now: i64) {
        let cap = |t: &mut i64| *t = (*t).min(now);
        let subscriptions = &mut self.subscriptions;
        subscriptions.feeds.values_mut().for_each(|v| cap(&mut v.1));
        subscriptions.categories.values_mut().for_each(|v| cap(&mut v.1));
        subscriptions.routes.values_mut().for_each(|v| cap(&mut v.1));
        subscriptions.names.values_mut().for_each(|v| cap(&mut v.1));
        subscriptions.filters.values_mut().for_each(|v| cap(&mut v.1));
        subscriptions.cache.iter_mut().for_each(|v| cap(&mut v.1));
        for feed in self.feeds.values_mut() {
            cap(&mut feed.meta_t);
            for item in feed.items.values_mut() {
                cap(&mut item.t);
                item.published = item.published.min(now / 1000);
            }
        }
        for state in self.state.items.values_mut() {
            state.r.iter_mut().chain(state.f.iter_mut()).for_each(|v| cap(&mut v.1));
        }
    }

    /// Leaves out the text of every article that isn't a favorite. Those
    /// articles are dated as old as can be, so importing the backup never
    /// replaces the text a device already has with nothing.
    fn leave_out_text(&mut self) {
        let favorites: HashSet<&String> = self
            .state
            .items
            .iter()
            .filter(|(_, state)| state.f.as_ref().is_some_and(|f| f.0))
            .map(|(k, _)| k)
            .collect();
        for item in self.feeds.values_mut().flat_map(|feed| feed.items.iter_mut()) {
            if !favorites.contains(item.0) && !item.1.content.is_empty() {
                item.1.content.clear();
                item.1.t = 0;
            }
        }
    }

    /// Moves timestamps before `min` (ms) up to it, so the changes count as
    /// made after an erase at `min - 1`.
    fn lift_times(&mut self, min: i64) {
        let lift = |t: &mut i64| *t = (*t).max(min);
        let subscriptions = &mut self.subscriptions;
        subscriptions.feeds.values_mut().for_each(|v| lift(&mut v.1));
        subscriptions.categories.values_mut().for_each(|v| lift(&mut v.1));
        subscriptions.routes.values_mut().for_each(|v| lift(&mut v.1));
        subscriptions.names.values_mut().for_each(|v| lift(&mut v.1));
        subscriptions.filters.values_mut().for_each(|v| lift(&mut v.1));
        subscriptions.cache.iter_mut().for_each(|v| lift(&mut v.1));
        for feed in self.feeds.values_mut() {
            lift(&mut feed.meta_t);
            feed.items.values_mut().for_each(|item| lift(&mut item.t));
        }
        for state in self.state.items.values_mut() {
            state.r.iter_mut().chain(state.f.iter_mut()).for_each(|v| lift(&mut v.1));
        }
    }
}

/// Everything Feedstr stores for this account, except the Sync Key and device settings.
/// A backup file's contents, and whether the text of articles that aren't
/// favorites was left out to keep it small enough to import again.
pub struct BackupFile {
    pub json: String,
    pub text_left_out: bool,
}

/// Everything this device has, as a backup file. If it would be too big to
/// import again, the text of articles that aren't favorites is left out:
/// they keep their titles and links, and their feeds usually still have them.
pub fn export_backup(db: &Db) -> Result<BackupFile> {
    export_backup_within(db, MAX_IMPORT_BYTES)
}

/// [`export_backup`], at most `max` bytes.
fn export_backup_within(db: &Db, max: usize) -> Result<BackupFile> {
    let mut backup = backup(db)?;
    let json = serde_json::to_string_pretty(&backup)?;
    if json.len() <= max {
        return Ok(BackupFile { json, text_left_out: false });
    }
    backup.leave_out_text();
    let json = serde_json::to_string_pretty(&backup)?;
    if json.len() > max {
        bail!(
            "the backup would be too big to import again (over {} MB), even without the text of articles that \
             aren't favorites",
            max >> 20
        );
    }
    Ok(BackupFile { json, text_left_out: true })
}

/// Everything this device has, kept in the database while an erase replaces
/// it (see [`Db::restore_kept`]): all of it, since it's never a file to import.
pub(crate) fn kept_backup(db: &Db) -> Result<String> {
    Ok(serde_json::to_string(&backup(db)?)?)
}

fn backup(db: &Db) -> Result<Backup> {
    // Everything this device has, including feeds it doesn't sync.
    let mut subscriptions = db.local_subscriptions()?;
    // The salt names this account's documents on relays, and an erase is about
    // this account's relay data too; neither is part of the content. The relay
    // list is how this device reaches the account, so it stays out as well.
    subscriptions.salt = None;
    subscriptions.erased_at = None;
    subscriptions.relays = Default::default();
    let mut feeds = BTreeMap::new();
    for feed in db.all_feeds()? {
        feeds.insert(feed.url.clone(), db.feed_backup(&feed.url)?);
    }
    Ok(Backup {
        format: BACKUP_FORMAT.into(),
        version: BACKUP_VERSION,
        exported_at: now_ms(),
        subscriptions,
        feeds,
        state: db.all_state()?,
    })
}

/// Turns an imported file into text, refusing files too big to import.
pub fn imported_text(bytes: Vec<u8>) -> Result<String> {
    if bytes.len() > MAX_IMPORT_BYTES {
        bail!("that file is too big to import (over {} MB)", MAX_IMPORT_BYTES >> 20);
    }
    String::from_utf8(bytes).context("not a text file")
}

pub struct BackupImport {
    pub feeds: usize,
    pub items: usize,
}

/// Merges a backup into the database.
pub fn import_backup(db: &Db, json: &str) -> Result<BackupImport> {
    #[derive(Deserialize)]
    struct Header {
        format: String,
        version: u32,
    }
    let header: Header = serde_json::from_str(json).context("not a Feedstr backup")?;
    if header.format != BACKUP_FORMAT {
        bail!("not a Feedstr backup");
    }
    if header.version > BACKUP_VERSION {
        bail!("this backup was made by a newer version of Feedstr");
    }
    let mut backup: Backup = serde_json::from_str(json).context("the backup is damaged")?;
    backup.cap_times(now_ms());
    import(db, backup)
}

/// Puts back what [`kept_backup`] saved just before this device's data was
/// erased because the account's was, with every change dated `after` (ms) or
/// later, so it counts as made after the erase (see [`Db::joining_account`]).
pub(crate) fn restore_after_erase(db: &Db, json: &str, after: i64) -> Result<()> {
    let mut backup: Backup = serde_json::from_str(json)?;
    backup.lift_times(after);
    import(db, backup).map(|_| ())
}

fn import(db: &Db, mut backup: Backup) -> Result<BackupImport> {
    backup.subscriptions.salt = None;
    backup.subscriptions.erased_at = None;
    backup.subscriptions.relays = Default::default();
    // A backup (maybe someone else's) can send feeds through Tor or I2P,
    // never take them off: that's for the feed's menu.
    backup.subscriptions.routes.retain(|_, route| !route.0.is_empty());
    db.merge_subscriptions(&backup.subscriptions)?;
    for (url, feed) in &backup.feeds {
        db.merge_feed_items(url, feed)?;
    }
    db.import_state(&backup.state)?;
    let items = backup.feeds.values().map(|f| f.items.len()).sum();
    Ok(BackupImport { feeds: backup.subscriptions.feeds.values().filter(|s| s.0).count(), items })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::View;
    use crate::docs::{self, Item};

    #[test]
    fn parses_opml_with_folders() {
        let xml = r#"<?xml version="1.0"?>
            <opml version="1.0"><head><title>Mine</title></head><body>
              <outline text="Tech">
                <outline type="rss" text="A &amp; B" xmlUrl="https://a.example/feed?x=1&amp;y=2" htmlUrl="https://a.example"/>
                <outline type="rss" title="Only title" xmlurl="https://b.example/rss"></outline>
              </outline>
              <outline type="rss" text="Duplicate" xmlUrl="https://b.example/rss"/>
              <outline text="Not a feed"/>
            </body></opml>"#;
        let feeds = parse_opml(xml).unwrap();
        assert_eq!(
            feeds,
            [
                OpmlFeed {
                    url: "https://a.example/feed?x=1&y=2".into(),
                    title: "A & B".into(),
                    site: "https://a.example".into(),
                    category: "Tech".into(),
                },
                OpmlFeed {
                    url: "https://b.example/rss".into(),
                    title: "Only title".into(),
                    site: String::new(),
                    category: "Tech".into(),
                },
            ]
        );
        assert!(parse_opml("<html><body>hi</body></html>").is_err());
        assert!(parse_opml("not xml at all <<<").is_err());
    }

    #[test]
    fn opml_entries_are_kept_to_size() {
        let long_url = format!("https://a.example/{}", "x".repeat(crate::feeds::MAX_LINK_BYTES));
        let long_title = "é".repeat(crate::feeds::MAX_TITLE_BYTES);
        let xml = format!(
            r#"<opml version="2.0"><body>
              <outline type="rss" text="Too long" xmlUrl="{long_url}"/>
              <outline type="rss" text="{long_title}" xmlUrl="https://b.example/rss"/>
            </body></opml>"#
        );
        let feeds = parse_opml(&xml).unwrap();
        assert_eq!(feeds.len(), 1);
        assert_eq!(feeds[0].url, "https://b.example/rss");
        assert_eq!(feeds[0].title.len(), crate::feeds::MAX_TITLE_BYTES);
    }

    #[test]
    fn opml_imports_only_fetchable_feeds_and_names_local_ones() {
        let db = Db::open_memory().unwrap();
        let xml = r#"<opml version="2.0"><body>
            <outline type="rss" text="Web" xmlUrl="https://a.example/feed"/>
            <outline type="rss" text="Router" xmlUrl="http://192.168.1.1/reboot"/>
            <outline type="rss" text="Gemini" xmlUrl="gemini://capsule.example/"/>
            <outline type="rss" text="Local file" xmlUrl="file:///etc/passwd"/>
            <outline type="rss" text="No scheme" xmlUrl="b.example/feed"/>
            <outline type="rss" text="Script" xmlUrl="javascript:alert(1)"/>
          </body></opml>"#;
        let import = import_opml(&db, xml).unwrap();
        assert_eq!(import.added, ["https://a.example/feed", "http://192.168.1.1/reboot", "gemini://capsule.example/"]);
        assert_eq!(import.skipped, 3);
        assert_eq!(import.local, ["http://192.168.1.1/reboot"]);
        assert!(!db.subscribed_feeds().unwrap().iter().any(|url| url.starts_with("file:")));
    }

    #[test]
    fn opml_round_trip() {
        let feed = |url: &str, category: &str| OpmlFeed {
            url: url.into(),
            title: "<Tom's> feed".into(),
            site: String::new(),
            category: category.into(),
        };
        let feeds = vec![feed("https://x.example/f?a=1&b=\"2\"", "News & more"), feed("https://y.example/", "")];
        assert_eq!(parse_opml(&write_opml(&feeds)).unwrap(), feeds);
    }

    #[test]
    fn opml_import_and_export() {
        let db = Db::open_memory().unwrap();
        db.set_subscribed("https://old.example/feed", true).unwrap();
        let xml = write_opml(&[
            OpmlFeed { url: "https://old.example/feed".into(), ..Default::default() },
            OpmlFeed { url: "https://new.example/feed".into(), title: "New".into(), ..Default::default() },
        ]);
        let import = import_opml(&db, &xml).unwrap();
        assert_eq!((import.added, import.already_subscribed), (vec!["https://new.example/feed".to_string()], 1));
        let exported = parse_opml(&export_opml(&db).unwrap()).unwrap();
        assert!(exported.iter().all(|f| f.category.is_empty()));
        let titles: Vec<&str> = exported.iter().map(|f| f.title.as_str()).collect();
        assert_eq!(titles, ["https://old.example/feed", "New"]);
    }

    fn sample() -> (Db, String, String) {
        let db = Db::open_memory().unwrap();
        let feed = "https://example.com/feed";
        db.set_subscribed(feed, true).unwrap();
        let published = now_ms() / 1000;
        // An old item too: backups hold everything, not just what's cached on relays.
        let items: Vec<(String, Item)> = [("a", published), ("b", 1)]
            .into_iter()
            .map(|(guid, published)| {
                (guid.to_string(), Item { title: guid.into(), published, t: published * 1000, ..Default::default() })
            })
            .collect();
        db.store_fetched(feed, "Example", "https://example.com", &items).unwrap();
        let (a, b) = (docs::item_key(feed, "a"), docs::item_key(feed, "b"));
        db.set_read(std::slice::from_ref(&a), true).unwrap();
        db.set_fav(&b, true).unwrap();
        db.ensure_salt().unwrap();
        (db, a, b)
    }

    #[test]
    fn backup_restores_everything_on_another_device() {
        let (db, a, b) = sample();
        let backup = export_backup(&db).unwrap().json;
        let other = Db::open_memory().unwrap();
        let import = import_backup(&other, &backup).unwrap();
        assert_eq!((import.feeds, import.items), (1, 2));
        let items = other.items(&View::All, false).unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().any(|i| i.key == a && !i.unread));
        assert!(items.iter().any(|i| i.key == b && i.fav));
        assert_eq!(other.feeds().unwrap()[0].title, "Example");
        // The salt stays with the account it belongs to.
        assert!(other.salt().unwrap().is_none());
    }

    #[test]
    fn backups_too_big_to_import_leave_out_the_text_of_articles_that_arent_favorites() {
        let (db, a, b) = sample();
        let feed = "https://example.com/feed";
        let long = |guid: &str| {
            let item =
                Item { title: guid.into(), content: format!("{guid} {}", "x".repeat(10_000)), ..Default::default() };
            (guid.to_string(), Item { published: 5, t: 5_000, ..item })
        };
        db.store_fetched(feed, "Example", "https://example.com", &[long("a"), long("b")]).unwrap();
        let text = |db: &Db, key: &str| db.feed_backup(feed).unwrap().items[key].content.clone();
        let whole = export_backup_within(&db, usize::MAX).unwrap();
        assert!(!whole.text_left_out);
        // Too big: only the favorite (b) keeps its text.
        let file = export_backup_within(&db, whole.json.len() - 1).unwrap();
        assert!(file.text_left_out && file.json.len() < whole.json.len() - 10_000);
        let other = Db::open_memory().unwrap();
        import_backup(&other, &file.json).unwrap();
        assert_eq!(other.items(&View::All, false).unwrap().len(), 2);
        assert!(text(&other, &a).is_empty() && text(&other, &b).starts_with("b "));
        // Importing it where the text is still there keeps the text.
        import_backup(&db, &file.json).unwrap();
        assert!(text(&db, &a).starts_with("a "));
        // Still too big: refused.
        assert!(export_backup_within(&db, 1_000).is_err());
        // What's kept through an erase always has everything.
        assert!(kept_backup(&db).unwrap().contains("a xxx"));
    }

    #[test]
    fn backups_leave_the_relay_list_alone() {
        let (db, _, _) = sample();
        crate::worker::set_relays(&db, &["wss://mine.example".into()]).unwrap();
        let backup = export_backup(&db).unwrap().json;
        assert!(!backup.contains("mine.example"));
        let other = Db::open_memory().unwrap();
        crate::worker::set_relays(&other, &["wss://theirs.example".into()]).unwrap();
        // Even a hand-edited backup with relays in it doesn't change them.
        let mut json: serde_json::Value = serde_json::from_str(&backup).unwrap();
        json["subscriptions"]["relays"] = serde_json::to_value(db.subscriptions_doc().unwrap().relays).unwrap();
        import_backup(&other, &json.to_string()).unwrap();
        assert_eq!(crate::worker::relays(&other), ["wss://theirs.example"]);
    }

    #[test]
    fn backups_can_send_feeds_through_tor_but_never_take_them_off() {
        let feed = "https://a.example/feed";
        let theirs = Db::open_memory().unwrap();
        theirs.set_subscribed(feed, true).unwrap();
        theirs.set_route(feed, "tor").unwrap();
        let ours = Db::open_memory().unwrap();
        import_backup(&ours, &export_backup(&theirs).unwrap().json).unwrap();
        assert_eq!(ours.route(feed).unwrap(), "tor");
        // A newer backup saying "directly" changes nothing.
        theirs.set_route(feed, "").unwrap();
        import_backup(&ours, &export_backup(&theirs).unwrap().json).unwrap();
        assert_eq!(ours.route(feed).unwrap(), "tor");
    }

    #[test]
    fn importing_an_old_backup_keeps_newer_changes() {
        let (db, a, _) = sample();
        let backup = export_backup(&db).unwrap().json;
        db.set_read(std::slice::from_ref(&a), false).unwrap();
        db.set_subscribed("https://example.com/feed", false).unwrap();
        import_backup(&db, &backup).unwrap();
        let items = db.items(&View::Feed("https://example.com/feed".into()), false).unwrap();
        assert!(items.iter().any(|i| i.key == a && i.unread));
        assert!(db.subscribed_feeds().unwrap().is_empty());
    }

    #[test]
    fn refuses_files_too_big_to_import() {
        assert_eq!(imported_text(b"<opml/>".to_vec()).unwrap(), "<opml/>");
        assert!(imported_text(vec![b' '; MAX_IMPORT_BYTES + 1]).is_err());
        assert!(imported_text(vec![0xff, 0xfe]).is_err());
    }

    #[test]
    fn rejects_other_files() {
        let db = Db::open_memory().unwrap();
        assert!(import_backup(&db, "{\"hello\": 1}").is_err());
        assert!(import_backup(&db, "<opml/>").is_err());
        let newer = r#"{"format":"feedstr-backup","version":99}"#;
        assert!(import_backup(&db, newer).err().unwrap().to_string().contains("newer version"));
    }

    #[test]
    fn opml_folders_become_categories() {
        let db = Db::open_memory().unwrap();
        db.set_subscribed("https://kept.example/feed", true).unwrap();
        db.set_category("https://kept.example/feed", "Mine").unwrap();
        let xml = write_opml(&[
            OpmlFeed { url: "https://kept.example/feed".into(), category: "Theirs".into(), ..Default::default() },
            OpmlFeed { url: "https://new.example/feed".into(), category: "News".into(), ..Default::default() },
        ]);
        import_opml(&db, &xml).unwrap();
        assert_eq!(db.categories().unwrap(), ["Mine", "News"]);
        let exported = parse_opml(&export_opml(&db).unwrap()).unwrap();
        let categories: Vec<&str> = exported.iter().map(|f| f.category.as_str()).collect();
        assert_eq!(categories, ["Mine", "News"]);
    }

    #[test]
    fn times_from_the_future_in_a_backup_dont_stick() {
        let (db, a, _) = sample();
        let feed = "https://example.com/feed";
        let mut json: serde_json::Value = serde_json::from_str(&export_backup(&db).unwrap().json).unwrap();
        // A hand-edited backup whose changes claim to be the newest there can ever be.
        json["subscriptions"]["feeds"][feed][1] = i64::MAX.into();
        json["state"]["items"][&a]["r"][1] = i64::MAX.into();
        json["feeds"][feed]["meta_t"] = i64::MAX.into();
        for item in json["feeds"][feed]["items"].as_object_mut().unwrap().values_mut() {
            item["t"] = i64::MAX.into();
            item["published"] = i64::MAX.into();
        }
        let other = Db::open_memory().unwrap();
        import_backup(&other, &json.to_string()).unwrap();
        let now = now_ms();
        assert!(other.all_state().unwrap().items[&a].r.as_ref().unwrap().1 <= now);
        assert!(other.items(&View::All, false).unwrap().iter().all(|i| i.published <= now / 1000));
        // Later changes still win.
        other.set_read(std::slice::from_ref(&a), false).unwrap();
        assert!(other.items(&View::All, false).unwrap().iter().any(|i| i.key == a && i.unread));
        other.set_subscribed(feed, false).unwrap();
        assert!(other.subscribed_feeds().unwrap().is_empty());
    }

    #[test]
    fn importing_a_backup_never_erases() {
        let (db, _, _) = sample();
        let backup = export_backup(&db).unwrap().json;
        assert!(!backup.contains("erased_at"));
        // Even a hand-edited backup that says "erased" doesn't erase anything.
        let mut json: serde_json::Value = serde_json::from_str(&backup).unwrap();
        json["subscriptions"]["erased_at"] = (now_ms() + 1_000_000).into();
        import_backup(&db, &json.to_string()).unwrap();
        assert_eq!(db.erased_at().unwrap(), 0);
        assert_eq!(db.subscribed_feeds().unwrap().len(), 1);
    }
}
