use super::*;

fn fixture(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("feeds")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// `(item_key, ts, ts_source)` of every entry.
fn keys(feed: &Feed) -> Vec<(String, Option<u64>, Option<TsSource>)> {
    feed.items
        .iter()
        .map(|i| (i.doc.item_key.clone(), i.doc.ts, i.ts_source))
        .collect()
}

fn parse_fixture(name: &str, base: Option<&str>) -> Feed {
    parse(&fixture(name), base).unwrap_or_else(|e| panic!("{name}: {e:#}"))
}

use TsSource::*;

#[test]
fn wordpress() {
    let f = parse_fixture("wordpress.xml", None);
    assert_eq!(f.title, "Garden Notes");
    assert_eq!(f.link.as_deref(), Some("https://garden.example.org/"));
    assert_eq!(
        keys(&f),
        [
            (
                "https://garden.example.org/?p=123".into(),
                Some(1709633700000),
                Some(Published)
            ),
            (
                "https://garden.example.org/?p=122".into(),
                Some(1709535600000),
                Some(Published)
            ),
        ]
    );
    let d = &f.items[0].doc;
    assert_eq!(d.title, "Planting tulips – late but fine");
    assert_eq!(d.author.as_deref(), Some("alice"));
    assert_eq!(d.link, "https://garden.example.org/2024/03/05/tulips/");
    assert_eq!(
        d.text,
        "Tulips can **still** go in, see [the bulb guide](<https://garden.example.org/guides/bulbs/>).\n\n\
         ![red tulip](<https://garden.example.org/wp-content/uploads/tulip.jpg>)\n\n\
         - Dig 15 cm\n- Point up"
    );
    assert!(!d.text.contains("alert"));
    assert_eq!(f.items[1].doc.text, "It is warm.");
    assert_eq!(f.items[1].doc.author.as_deref(), Some("bob"));
}

#[test]
fn blogger_keeps_updated() {
    let f = parse_fixture("blogger.xml", None);
    assert_eq!(
        keys(&f),
        [(
            "tag:blogger.com,1999:blog-123.post-456".into(),
            Some(1709323200000),
            Some(Published)
        )]
    );
    let i = &f.items[0];
    assert_eq!(i.updated, Some(1709400600000));
    assert_eq!(i.doc.text, "The **bridge** is done.\nPhotos soon.");
    // Entry without its own author: the feed's.
    assert_eq!(i.doc.author.as_deref(), Some("Carol"));
}

#[test]
fn hugo_code_and_headings() {
    let f = parse_fixture("hugo.xml", None);
    assert_eq!(
        keys(&f),
        [(
            "https://devlog.example.net/posts/rust-2024/".into(),
            Some(1709424000000),
            Some(Published)
        )]
    );
    assert_eq!(
        f.items[0].doc.text,
        "## Why\n\nLet chains, finally. Use `if let` with `&&`.\n\n```\nif let Some(x) = a && x > 1 {}\n```"
    );
}

#[test]
fn jekyll_relative_links() {
    let f = parse_fixture("jekyll.xml", Some("https://blog.example.com/feed.xml"));
    assert_eq!(
        keys(&f),
        [(
            "/2024/02/28/hello".into(),
            Some(1709078400000),
            Some(Published)
        )]
    );
    let i = &f.items[0];
    assert_eq!(f.title, "Hello & Welcome");
    assert_eq!(i.doc.title, "Hello & goodbye");
    assert_eq!(i.doc.link, "https://blog.example.com/2024/02/28/hello.html");
    assert_eq!(i.updated, Some(1709078400000));
    assert_eq!(
        i.doc.text,
        "See [about](<https://blog.example.com/about/>)."
    );

    // In a web container: links stay on Freenet.
    let f = parse_fixture("jekyll.xml", Some("freenet:SITE/blog/feed.xml"));
    assert_eq!(f.link.as_deref(), Some("freenet:SITE/"));
    assert_eq!(f.items[0].doc.link, "freenet:SITE/2024/02/28/hello.html");
}

#[test]
fn mastodon_has_no_title_and_media() {
    let f = parse_fixture("mastodon.xml", None);
    assert_eq!(
        keys(&f),
        [(
            "https://mastodon.social/@bob/111222333".into(),
            Some(1709734925000),
            Some(Published)
        )]
    );
    let d = &f.items[0].doc;
    assert_eq!(d.title, "");
    assert_eq!(
        d.text,
        r"Look at this \*cat\* [\#cats](<https://mastodon.social/tags/cats>)"
    );
    assert_eq!(
        d.attachments,
        ["https://files.mastodon.social/media/cat.jpg"]
    );
    assert_eq!(d.author.as_deref(), None);
}

#[test]
fn youtube_media_group() {
    let f = parse_fixture("youtube.xml", None);
    assert_eq!(
        keys(&f),
        [(
            "yt:video:abc123".into(),
            Some(1709827206000),
            Some(Published)
        )]
    );
    let i = &f.items[0];
    assert_eq!(i.updated, Some(1709859723000));
    assert_eq!(i.doc.link, "https://www.youtube.com/watch?v=abc123");
    assert_eq!(i.doc.author.as_deref(), Some("Woodshop"));
    assert_eq!(
        i.doc.attachments,
        [
            "https://www.youtube.com/v/abc123?version=3",
            "https://i1.ytimg.com/vi/abc123/hqdefault.jpg"
        ]
    );
}

#[test]
fn substack_quotes_lists_enclosure() {
    let f = parse_fixture("substack.xml", None);
    assert_eq!(
        keys(&f),
        [(
            "https://weekly.substack.com/p/issue-42".into(),
            Some(1709816474000),
            Some(Published)
        )]
    );
    let d = &f.items[0].doc;
    assert_eq!(d.author.as_deref(), Some("Erin Example"));
    assert_eq!(
        d.text,
        "### Intro\n\n> Quote one.\n>\n> Quote two.\n\n1. first\n2. second"
    );
    assert_eq!(
        d.attachments,
        ["https://substackcdn.com/image/fetch/cover.png"]
    );
}

#[test]
fn podcast_enclosure_and_est() {
    let f = parse_fixture("podcast.xml", None);
    assert_eq!(
        keys(&f),
        [(
            "nightradio-ep7".into(),
            Some(1709895600000),
            Some(Published)
        )]
    );
    assert_eq!(
        f.items[0].doc.attachments,
        ["https://cdn.example.com/ep7.mp3"]
    );
    assert_eq!(f.items[0].doc.text, "All about owls.");
}

#[test]
fn rss1_dc_date() {
    let f = parse_fixture("rdf.xml", None);
    // feed-rs does not read `rdf:about`: the key is the link-and-title hash.
    let key = item_id(Some("https://news.example.de/a/1"), "Erster Artikel");
    assert_eq!(keys(&f), [(key, Some(1709974800000), Some(Published))]);
    assert_eq!(f.items[0].doc.author.as_deref(), Some("Greta"));
}

#[test]
fn json_feed() {
    let f = parse_fixture("jsonfeed.json", None);
    assert_eq!(
        keys(&f),
        [
            ("1".into(), Some(1710068400000), Some(Published)),
            ("2".into(), Some(1710147600000), Some(Updated)),
        ]
    );
    assert_eq!(f.items[0].doc.text, "Hello *world*");
    assert_eq!(f.items[1].doc.text, "Edited note");
    assert_eq!(f.items[0].doc.author.as_deref(), Some("Hana"));
}

#[test]
fn broken_dates_and_missing_ids() {
    let f = parse_fixture("broken.xml", Some("https://broken.example.com/feed.xml"));
    let got = keys(&f);
    let expect: [(&str, Option<u64>, Option<TsSource>); 9] = [
        ("de-cest", Some(1710230400000), Some(Published)),
        ("fr-h", Some(1710239400000), Some(Published)),
        ("es-de", Some(1709596800000), Some(Published)),
        ("no-tz", Some(1709632800000), Some(Published)),
        ("long-pst", Some(1709661600000), Some(Published)),
        ("it", Some(1710404100000), Some(Published)),
        ("pl", Some(1710460800000), Some(Published)),
        ("nl-pt", Some(1710604800000), Some(Published)),
        ("garbage", None, None),
    ];
    for (i, (key, ts, src)) in expect.iter().enumerate() {
        assert_eq!(got[i], ((*key).to_owned(), *ts, *src), "entry {i}");
    }
    // No guid: blake3(link ‖ title), the same on every parse.
    let last = &f.items[9];
    assert_eq!(last.doc.item_key.len(), 64);
    assert_eq!(last.doc.ts, None);
    assert_eq!(last.ts_source, None);
    assert_eq!(last.doc.link, "https://broken.example.com/posts/nodate");
    assert_eq!(last.doc.text, "Plain text body");
    let again = parse_fixture("broken.xml", Some("https://broken.example.com/feed.xml"));
    assert_eq!(again.items[9].doc.item_key, last.doc.item_key);
}

#[test]
fn dates() {
    let ms = |s| parse_date_ms(s);
    assert_eq!(ms("2024-03-05T10:15:00Z"), Some(1709633700000));
    assert_eq!(ms("2024-03-05T11:15:00+0100"), Some(1709633700000));
    assert_eq!(ms("2024-03-05"), Some(1709596800000));
    assert_eq!(ms("Tue, 05 Mar 2024 10:15:00 UTC"), Some(1709633700000));
    assert_eq!(ms("Tue, 05 Mar 2024 10:15:00 -0000"), Some(1709633700000));
    assert_eq!(ms("Thurs, 05 Mar 2024 10:15:00 GMT"), Some(1709633700000));
    assert_eq!(ms("5. März 2024 11:15 MEZ"), Some(1709633700000));
    assert_eq!(ms("05.03.2024 10:15"), Some(1709633700000));
    assert_eq!(ms("2024/03/05 10:15:00"), Some(1709633700000));
    assert_eq!(ms("5 março 2024"), Some(1709596800000));
    assert_eq!(ms("1960-01-01"), None, "before 1970");
    assert_eq!(ms(""), None);
    assert_eq!(ms("soon"), None);
}

#[test]
fn sniffing() {
    for name in [
        "wordpress.xml",
        "blogger.xml",
        "hugo.xml",
        "jekyll.xml",
        "mastodon.xml",
        "youtube.xml",
        "substack.xml",
        "podcast.xml",
        "rdf.xml",
        "jsonfeed.json",
    ] {
        assert!(is_feed(&fixture(name)), "{name}");
    }
    assert!(is_feed(
        b"\xef\xbb\xbf  <?xml version=\"1.0\"?>\n<!-- c --><!DOCTYPE rss><?xml-stylesheet href=\"x\"?>\n<rss version=\"2.0\">"
    ));
    assert!(is_feed(
        b"<atom:feed xmlns:atom=\"http://www.w3.org/2005/Atom\">"
    ));
    assert!(!is_feed(b"<!DOCTYPE html><html><head><title>x</title>"));
    assert!(!is_feed(b"{\"version\": 1, \"items\": []}"));
    assert!(!is_feed(b"\x89PNG\r\n"));
    assert!(!is_feed(b""));
}

#[test]
fn discovery() {
    let html = r#"<html><head>
        <link rel="stylesheet" href="s.css">
        <link rel="alternate" type="application/rss+xml" title="RSS" href="/feed.xml">
        <link rel="alternate" type="application/atom+xml" href="atom.xml">
        <link rel="alternate" type="text/html" hreflang="de" href="/de/">
        <link rel="Alternate home" type="application/feed+json" href="feed.json">
        <link rel="alternate" type="application/rss+xml" href="/feed.xml">
        </head></html>"#;
    assert_eq!(discover(html), ["/feed.xml", "atom.xml", "feed.json"]);
    assert!(discover("<p>no feeds</p>").is_empty());
}

#[test]
fn resolving() {
    assert_eq!(
        resolve("freenet:ID/blog/feed.xml", "post/a.html"),
        "freenet:ID/blog/post/a.html"
    );
    assert_eq!(
        resolve("freenet:ID/blog/feed.xml", "../x.html"),
        "freenet:ID/x.html"
    );
    assert_eq!(
        resolve("freenet:ID/blog/feed.xml", "/x.html"),
        "freenet:ID/x.html"
    );
    assert_eq!(resolve("freenet:ID", "x.html"), "freenet:ID/x.html");
    assert_eq!(
        resolve("https://a.example/b/c", "d"),
        "https://a.example/b/d"
    );
    assert_eq!(
        resolve("https://a.example/b/c", "freenet:OTHER"),
        "freenet:OTHER"
    );
    assert_eq!(resolve("", "rel/x"), "rel/x");
}

#[test]
fn extract_scans_links() {
    let id = "2FktEfxJCLqpxpgsJtit9odXioQqiKDvdq8zHDvhRTp1";
    let other = "122f6AR7PyF8d8mhczuNQM4xrLtBf5t8g2iB7PEVT7KC";
    let feed = format!(
        r#"<rss version="2.0"><channel><title>F</title>
        <item><guid>a</guid><title>A</title><link>post/a.html</link>
        <description>&lt;a href="freenet:{other}/x"&gt;x&lt;/a&gt;</description></item>
        </channel></rss>"#
    );
    let ex = extract(id, feed.as_bytes()).unwrap();
    assert_eq!(ex.docs.len(), 1);
    assert_eq!(ex.docs[0].link, format!("freenet:{id}/post/a.html"));
    assert!(ex.discovered.iter().any(|d| d.id == other && !d.candidate));
    assert!(extract(id, b"not a feed").is_err());
}

const BLOG: &str = "CaK7kGohya2cLhoXQTLgBsrjDVLZKszD6ktexjRSaXCf";

#[test]
fn gateway_links_become_freenet_links() {
    let id = BLOG;
    assert_eq!(
        gateway_to_freenet(&format!("http://127.0.0.1:7509/v1/contract/web/{id}/posts/a/?x#y")),
        Some(format!("freenet:{id}/posts/a/"))
    );
    assert_eq!(
        gateway_to_freenet(&format!("https://gw.example/v1/contract/web/{id}")),
        Some(format!("freenet:{id}"))
    );
    // not a contract id, not the gateway path, not http
    assert_eq!(gateway_to_freenet("http://127.0.0.1:7509/v1/contract/web/nope/x"), None);
    assert_eq!(gateway_to_freenet(&format!("http://h/web/{id}/x")), None);
    assert_eq!(gateway_to_freenet(&format!("freenet:{id}/x")), None);
    assert_eq!(
        resolve(&format!("http://127.0.0.1:7509/v1/contract/web/{id}/"), "posts/b/"),
        format!("freenet:{id}/posts/b/")
    );
}

/// The Freenet blog's real feed (Hugo), read through a node's gateway: its links carry
/// the publisher's gateway URL.
#[test]
fn freenet_blog() {
    let f = parse_fixture("freenet-blog.xml", Some(&format!("freenet:{BLOG}/index.xml")));
    assert_eq!(f.title, "Freenet Blog");
    assert_eq!(f.items.len(), 5);
    for i in &f.items {
        assert!(
            i.doc.link.starts_with(&format!("freenet:{BLOG}/posts/")),
            "{}",
            i.doc.link
        );
        assert_eq!(i.ts_source, Some(Published), "{}", i.doc.title);
        assert!(i.doc.ts.is_some_and(|t| t > 1_700_000_000_000));
        assert!(!i.doc.text.contains("127.0.0.1:7509/v1/contract/web"), "{}", i.doc.text);
    }
    assert_eq!(f.items[0].doc.ts, Some(1_796_515_200_000)); // Sun, 06 Dec 2026 00:00:00 +0000
}
