//! What yt-dlp can't do for a signed-in account: like or dislike a video, and put it in
//! playlists. These go to YouTube's own web API (youtubei/v1) with `curl`, signed in with
//! the account's youtube.com cookies. The cookies and the sign-in header reach curl
//! through its standard input, never through the command line.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::youtube::{self, Auth, clean, is_video_id};

const ORIGIN: &str = "https://www.youtube.com";
const API: &str = "https://www.youtube.com/youtubei/v1/";
/// The web client these requests say they come from.
const CLIENT_VERSION: &str = "2.20250925.01.00";
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0";
/// Larger replies are refused (a playlist list is some tens of kilobytes).
const MAX_REPLY: u64 = 4 << 20;
/// How long cookies read from a browser are kept in memory, so that each action doesn't
/// make yt-dlp open the browser's cookie store (and the keyring) again.
const BROWSER_COOKIES_FOR: Duration = Duration::from_secs(300);
/// YouTube's front page, which says who the cookies sign in as (about a megabyte).
const MAX_PAGE: u64 = 16 << 20;
/// How long that answer is kept.
const IDENTITY_FOR: Duration = Duration::from_secs(1800);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rating {
    Like,
    Dislike,
    /// Take back a like or dislike.
    None,
}

impl Rating {
    fn endpoint(self) -> &'static str {
        match self {
            Rating::Like => "like/like",
            Rating::Dislike => "like/dislike",
            Rating::None => "like/removelike",
        }
    }

    /// "couldn't … <title>"
    pub fn verb(self) -> &'static str {
        match self {
            Rating::Like => "like",
            Rating::Dislike => "dislike",
            Rating::None => "remove the rating of",
        }
    }

    /// "… <title>", once it is done.
    pub fn done(self) -> &'static str {
        match self {
            Rating::Like => "liked",
            Rating::Dislike => "disliked",
            Rating::None => "rating removed:",
        }
    }
}

/// One of the account's playlists, as the "save to playlist" list shows it for a video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playlist {
    pub id: String,
    pub title: String,
    /// "private", "unlisted" or "public"; empty when YouTube doesn't say.
    pub privacy: String,
    /// The video is in it.
    pub contains: bool,
}

/// Like or dislike a video, or take the rating back (blocking; run it on a worker thread).
pub fn rate(video: &str, rating: Rating) -> Result<()> {
    check_video(video)?;
    post(rating.endpoint(), json!({ "target": { "videoId": video } }))?;
    Ok(())
}

/// The account's playlists (Watch later first), and which of them hold `video`.
pub fn playlists(video: &str) -> Result<Vec<Playlist>> {
    check_video(video)?;
    let reply = post(
        "playlist/get_add_to_playlist",
        json!({ "videoIds": [video], "excludeWatchLater": false }),
    )?;
    let found = parse_playlists(&reply);
    if found.is_empty() {
        bail!("YouTube listed no playlists for this account");
    }
    Ok(found)
}

/// Add `video` to a playlist, or remove it from there.
pub fn set_in_playlist(playlist: &str, video: &str, add: bool) -> Result<()> {
    check_video(video)?;
    if !is_playlist_id(playlist) {
        bail!("not a playlist id");
    }
    let action = if add {
        json!({ "action": "ACTION_ADD_VIDEO", "addedVideoId": video })
    } else {
        json!({ "action": "ACTION_REMOVE_VIDEO_BY_VIDEO_ID", "removedVideoId": video })
    };
    let reply = post(
        "browse/edit_playlist",
        json!({ "playlistId": playlist, "actions": [action] }),
    )?;
    match reply["status"].as_str() {
        Some("STATUS_SUCCEEDED") | None => Ok(()),
        Some(other) => bail!("YouTube answered {}", clean(other)),
    }
}

fn check_video(id: &str) -> Result<()> {
    if !is_video_id(id) {
        bail!("not a YouTube video");
    }
    Ok(())
}

fn is_playlist_id(id: &str) -> bool {
    (2..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn parse_playlists(reply: &Value) -> Vec<Playlist> {
    let Some(sections) = reply["contents"].as_array() else {
        return Vec::new();
    };
    sections
        .iter()
        .filter_map(|s| s["addToPlaylistRenderer"]["playlists"].as_array())
        .flatten()
        .filter_map(|p| {
            let p = &p["playlistAddToOptionRenderer"];
            let id = p["playlistId"].as_str().filter(|id| is_playlist_id(id))?;
            let title = text(&p["title"]).filter(|t| !t.is_empty())?;
            Some(Playlist {
                id: id.into(),
                title,
                privacy: p["privacy"]
                    .as_str()
                    .map(|s| clean(&s.to_lowercase()))
                    .unwrap_or_default(),
                // "SOME" only comes up for several videos at once.
                contains: p["containsSelectedVideos"].as_str() == Some("ALL"),
            })
        })
        .collect()
}

/// A YouTube text object: `simpleText`, or `runs` of text pieces.
fn text(v: &Value) -> Option<String> {
    let raw = match v["simpleText"].as_str() {
        Some(s) => s.to_string(),
        None => v["runs"]
            .as_array()?
            .iter()
            .filter_map(|r| r["text"].as_str())
            .collect(),
    };
    Some(clean(raw.trim()))
}

/// The sign-in of one request: the Cookie and Authorization header values.
struct Session {
    cookie: String,
    authorization: String,
}

/// (browser, read at, the Cookie header of its youtube.com cookies)
static BROWSER_COOKIES: Mutex<Option<(String, Instant, String)>> = Mutex::new(None);

fn forget_browser_cookies() {
    *BROWSER_COOKIES.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn session() -> Result<Session> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let cookies = match youtube::auth() {
        None => bail!("this needs a YouTube account: press L to sign in"),
        Some(Auth::CookiesFile(path)) => {
            let data =
                std::fs::read(&path).with_context(|| format!("can't read {}", path.display()))?;
            youtube_cookies(&String::from_utf8_lossy(&data), now)
        }
        Some(Auth::Browser(browser)) => {
            // Held while yt-dlp runs, so two actions at once read the browser once.
            let mut cache = BROWSER_COOKIES.lock().unwrap_or_else(|e| e.into_inner());
            match cache.as_ref() {
                Some((b, at, kept)) if *b == browser && at.elapsed() < BROWSER_COOKIES_FOR => {
                    parse_header(kept)
                }
                _ => {
                    let found = youtube_cookies(&youtube::browser_cookies(&browser)?, now);
                    *cache = Some((browser, Instant::now(), header(&found)));
                    found
                }
            }
        }
    };
    let value = |name: &str| cookies.iter().find(|c| c.0 == name).map(|c| c.1.as_str());
    let sapisid = value("SAPISID").or_else(|| value("__Secure-3PAPISID"));
    let Some(sapisid) = sapisid else {
        forget_browser_cookies();
        bail!("the youtube.com cookies are not signed in: press L to sign in again");
    };
    // One hash per cookie YouTube may check, as its own web client sends them.
    let mut authorization = format!("SAPISIDHASH {}", sapisid_hash(now, sapisid));
    for (scheme, name) in [
        ("SAPISID1PHASH", "__Secure-1PAPISID"),
        ("SAPISID3PHASH", "__Secure-3PAPISID"),
    ] {
        if let Some(v) = value(name) {
            authorization.push_str(&format!(" {scheme} {}", sapisid_hash(now, v)));
        }
    }
    Ok(Session {
        cookie: header(&cookies),
        authorization,
    })
}

/// (name, value) of the cookies in a Netscape cookie file that a request to
/// www.youtube.com carries: those of youtube.com itself, not expired.
fn youtube_cookies(text: &str, now: u64) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        let body = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        if body.starts_with('#') || line.chars().any(|c| c.is_control() && c != '\t') {
            continue;
        }
        let f: Vec<&str> = body.split('\t').collect();
        if f.len() != 7 || f[5].is_empty() {
            continue;
        }
        let domain = f[0].trim_start_matches('.');
        let expired = f[4].parse::<u64>().is_ok_and(|t| t != 0 && t < now);
        // `;` ends a cookie in the header, so a value with one can't be sent.
        if !matches!(domain, "youtube.com" | "www.youtube.com")
            || f[2] != "/"
            || expired
            || f[5].contains([';', '=', ' '])
            || f[6].contains(';')
        {
            continue;
        }
        match out.iter_mut().find(|c| c.0 == f[5]) {
            Some(c) => c.1 = f[6].to_string(),
            None => out.push((f[5].to_string(), f[6].to_string())),
        }
    }
    out
}

fn header(cookies: &[(String, String)]) -> String {
    let pairs: Vec<String> = cookies.iter().map(|(k, v)| format!("{k}={v}")).collect();
    pairs.join("; ")
}

fn parse_header(header: &str) -> Vec<(String, String)> {
    header
        .split("; ")
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// `<time>_<sha1 of "time cookie origin">`, YouTube's proof that the caller can read the cookie.
fn sapisid_hash(now: u64, cookie: &str) -> String {
    let digest = sha1(format!("{now} {cookie} {ORIGIN}").as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{now}_{hex}")
}

/// A value inside double quotes in a curl config file.
fn quoted(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Which of the browser's Google accounts the cookies act as, and which of its channels.
/// A browser signed in to several accounts numbers them, and one account can own several
/// channels; without these, requests go to the first account's own channel.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    /// The account's number among those signed in (`X-Goog-AuthUser`).
    index: String,
    /// The channel in use, when it is not the account's own.
    channel: Option<String>,
}

impl Default for Identity {
    fn default() -> Self {
        Identity {
            index: "0".into(),
            channel: None,
        }
    }
}

/// (the Cookie header it was read with, read at, the identity)
static IDENTITY: Mutex<Option<(String, Instant, Identity)>> = Mutex::new(None);

/// The identity YouTube's own page reports for these cookies (kept for a while: the
/// page is large). The first account's own channel when the page doesn't say.
fn identity(session: &Session) -> Identity {
    let mut cache = IDENTITY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((cookie, at, found)) = cache.as_ref()
        && *cookie == session.cookie
        && at.elapsed() < IDENTITY_FOR
    {
        return found.clone();
    }
    let config = format!("header = \"Cookie: {}\"\n", quoted(&session.cookie));
    let page = curl(&config, &["--compressed"], &format!("{ORIGIN}/"), MAX_PAGE);
    match page
        .ok()
        .filter(|p| p.1 == "200")
        .and_then(|p| parse_identity(&p.0))
    {
        Some(found) => {
            *cache = Some((session.cookie.clone(), Instant::now(), found.clone()));
            found
        }
        None => Identity::default(),
    }
}

/// The identity in the settings (`ytcfg`) of a YouTube page; None when it has none.
fn parse_identity(page: &str) -> Option<Identity> {
    let is_id = |v: &&str| {
        (1..=64).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    if cfg_value(page, "LOGGED_IN") != Some("true") {
        return None;
    }
    let index = cfg_value(page, "SESSION_INDEX")
        .filter(|v| (1..=3).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or("0");
    // DATASYNC_ID is "channel||account" for another channel, "account||" otherwise.
    let channel = cfg_value(page, "DELEGATED_SESSION_ID")
        .filter(is_id)
        .or_else(|| {
            cfg_value(page, "DATASYNC_ID")
                .and_then(|v| v.split_once("||"))
                .filter(|(_, account)| !account.is_empty())
                .map(|(channel, _)| channel)
                .filter(is_id)
        });
    Some(Identity {
        index: index.into(),
        channel: channel.map(str::to_string),
    })
}

/// The value of `"KEY":"value"` (or an unquoted number) in a page's settings.
fn cfg_value<'a>(page: &'a str, key: &str) -> Option<&'a str> {
    let mark = format!("\"{key}\":");
    let rest = page[page.find(&mark)? + mark.len()..].trim_start();
    let rest = rest.strip_prefix('"').unwrap_or(rest);
    Some(&rest[..rest.find(['"', ',', '}'])?])
}

/// Run curl on `url` with `config` (the headers that must stay off the command line) on
/// its standard input. Returns the reply and the HTTP status ("000": no answer).
fn curl(config: &str, args: &[&str], url: &str, max: u64) -> Result<(String, String)> {
    // -q first: ignore ~/.curlrc, so no proxy or cookie jar from it applies here.
    let mut child = Command::new("curl")
        .args(["-q", "--config", "-", "--silent", "--proto", "=https"])
        .args(["--max-time", "20", "--max-filesize", &max.to_string()])
        .args(["--user-agent", USER_AGENT])
        .args(args)
        // The HTTP status goes on a line of its own after the reply.
        .args(["--write-out", "\n%{http_code}", "--", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("could not run curl (is it installed?)")?;
    let sent = child
        .stdin
        .take()
        .context("no curl stdin")
        .and_then(|mut stdin| Ok(stdin.write_all(config.as_bytes())?));
    let mut out = Vec::new();
    let read = child
        .stdout
        .take()
        .context("no curl output")
        .and_then(|stdout| Ok(stdout.take(max + 16).read_to_end(&mut out)?));
    if sent.is_err() || read.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    sent?;
    read?;
    let out = String::from_utf8_lossy(&out);
    let (reply, status) = out.rsplit_once('\n').unwrap_or(("", &*out));
    Ok((reply.to_string(), status.trim().to_string()))
}

/// POST `body` (plus the client context) to an API endpoint as the signed-in account,
/// and return the reply.
fn post(endpoint: &str, mut body: Value) -> Result<Value> {
    let session = session()?;
    let who = identity(&session);
    body["context"] = json!({
        "client": { "clientName": "WEB", "clientVersion": CLIENT_VERSION, "hl": "en" }
    });
    let mut config = format!(
        "header = \"Cookie: {}\"\nheader = \"Authorization: {}\"\n",
        quoted(&session.cookie),
        quoted(&session.authorization),
    );
    if let Some(channel) = &who.channel {
        body["context"]["user"] = json!({ "onBehalfOfUser": channel });
        config.push_str(&format!(
            "header = \"X-Goog-PageId: {}\"\n",
            quoted(channel)
        ));
    }
    let (origin, x_origin) = (format!("Origin: {ORIGIN}"), format!("X-Origin: {ORIGIN}"));
    let auth_user = format!("X-Goog-AuthUser: {}", who.index);
    let version = format!("X-Youtube-Client-Version: {CLIENT_VERSION}");
    let body = body.to_string();
    let args = [
        "--header",
        "Content-Type: application/json",
        "--header",
        &origin,
        "--header",
        &x_origin,
        "--header",
        &auth_user,
        "--header",
        "X-Youtube-Client-Name: 1",
        "--header",
        &version,
        "--data-binary",
        &body,
    ];
    let url = format!("{API}{endpoint}?prettyPrint=false");
    let (reply, status) = curl(&config, &args, &url, MAX_REPLY)?;
    let reply: Value = serde_json::from_str(&reply).unwrap_or(Value::Null);
    match status.as_str() {
        "200" if reply.is_object() => Ok(reply),
        "200" => Err(anyhow!("unexpected reply from YouTube")),
        "000" => Err(anyhow!("couldn't reach YouTube")),
        code @ ("401" | "403") => {
            forget_browser_cookies();
            Err(anyhow!(
                "YouTube refused the sign-in ({code}): it may have expired, press L to sign in again"
            ))
        }
        code => {
            let said = reply["error"]["message"].as_str().unwrap_or("no details");
            let said: String = clean(said).chars().take(160).collect();
            Err(anyhow!("YouTube answered {}: {said}", clean(code)))
        }
    }
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&(data.len() as u64 * 8).to_be_bytes());
    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, c) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i / 20 {
                0 => ((b & c) | (!b & d), 0x5A82_7999),
                1 => (b ^ c ^ d, 0x6ED9_EBA1),
                2 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (h, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *h = h.wrapping_add(v);
        }
    }
    let mut out = [0; 20];
    for (o, v) in out.chunks_exact_mut(4).zip(h) {
        o.copy_from_slice(&v.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(data: &[u8]) -> String {
        sha1(data).iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha1_matches_the_standard_vectors() {
        assert_eq!(hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        assert_eq!(
            hex(&[b'a'; 1000]),
            "291e9a6c66994949b57ba5e650361e98fc36b1ba"
        );
    }

    #[test]
    fn sapisid_hash_has_the_time_and_a_sha1() {
        let hash = sapisid_hash(1_700_000_000, "abc/def");
        let (time, digest) = hash.split_once('_').unwrap();
        assert_eq!(time, "1700000000");
        assert_eq!(digest, hex(b"1700000000 abc/def https://www.youtube.com"));
    }

    #[test]
    fn keeps_the_cookies_youtube_gets() {
        let text = "# Netscape HTTP Cookie File\n\
            .youtube.com\tTRUE\t/\tTRUE\t1900000000\tSAPISID\told\n\
            .youtube.com\tTRUE\t/\tTRUE\t1900000000\tSAPISID\tabc/def\n\
            #HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t0\tLOGIN_INFO\txyz\r\n\
            .youtube.com\tTRUE\t/\tTRUE\t1600000000\tGONE\tx\n\
            .youtube.com\tTRUE\t/\tTRUE\t1900000000\tBAD\ta;b\n\
            music.youtube.com\tFALSE\t/\tTRUE\t1900000000\tPREF\tf=1\n\
            .google.com\tTRUE\t/\tTRUE\t1900000000\tSID\tsecret\n\
            .evilyoutube.com\tTRUE\t/\tTRUE\t1900000000\tSAPISID\tevil\n";
        let cookies = youtube_cookies(text, 1_700_000_000);
        let line = header(&cookies);
        assert_eq!(line, "SAPISID=abc/def; LOGIN_INFO=xyz");
        assert_eq!(parse_header(&line), cookies);
    }

    #[test]
    fn reads_the_account_and_channel_of_a_page() {
        let own =
            r#"ytcfg.set({"LOGGED_IN":true,"SESSION_INDEX":"2","DATASYNC_ID":"1234||","X":1});"#;
        let who = parse_identity(own).unwrap();
        assert_eq!((who.index.as_str(), who.channel), ("2", None));

        let other = r#"{"LOGGED_IN":true,"DATASYNC_ID":"777||1234","SESSION_INDEX":0,"DELEGATED_SESSION_ID":"777"}"#;
        let who = parse_identity(other).unwrap();
        assert_eq!(
            (who.index.as_str(), who.channel.as_deref()),
            ("0", Some("777"))
        );

        // No account number: the first one.
        let by_sync = r#"{"DATASYNC_ID":"888||1234","LOGGED_IN":true}"#;
        let who = parse_identity(by_sync).unwrap();
        assert_eq!(
            (who.index.as_str(), who.channel.as_deref()),
            ("0", Some("888"))
        );

        // Signed out, as YouTube serves it.
        let out = r#"{"DATASYNC_ID":"Vf9b0073d||","LOGGED_IN":false,"A":1}"#;
        assert_eq!(parse_identity(out), None);
    }

    #[test]
    fn quotes_curl_config_values() {
        assert_eq!(quoted(r#"a"b\c"#), r#"a\"b\\c"#);
    }

    #[test]
    fn reads_the_save_to_playlist_list() {
        let reply = json!({ "contents": [{ "addToPlaylistRenderer": { "playlists": [
            { "playlistAddToOptionRenderer": {
                "playlistId": "WL", "title": { "simpleText": "Watch later" },
                "privacy": "PRIVATE", "containsSelectedVideos": "NONE" } },
            { "playlistAddToOptionRenderer": {
                "playlistId": "PLabc_-123", "title": { "runs": [{ "text": "mix\u{1b}[31m" }] },
                "privacy": "PUBLIC", "containsSelectedVideos": "ALL" } },
            { "playlistAddToOptionRenderer": {
                "playlistId": "bad id!", "title": { "simpleText": "x" } } },
        ] } }] });
        let found = parse_playlists(&reply);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].id, "WL");
        assert!(!found[0].contains && found[0].privacy == "private");
        assert_eq!(found[1].title, "mix[31m");
        assert!(found[1].contains);
        assert!(parse_playlists(&json!({ "error": {} })).is_empty());
    }

    /// Sends one request to YouTube with made-up cookies, which it must refuse: checks
    /// that curl gets the headers and that the answer is read.
    /// `cargo test made_up_sign_in -- --ignored`
    #[test]
    #[ignore]
    fn made_up_sign_in_is_refused() {
        let path = std::env::temp_dir().join(format!("ytfx-test-{}.txt", std::process::id()));
        let line = ".youtube.com\tTRUE\t/\tTRUE\t0\tSAPISID\tnot\"a/real\\one\n";
        std::fs::write(&path, line).unwrap();
        youtube::set_auth(Some(Auth::CookiesFile(path.clone())));
        let err = playlists("dQw4w9WgXcQ").unwrap_err().to_string();
        youtube::set_auth(None);
        std::fs::remove_file(&path).unwrap();
        assert!(err.contains("refused the sign-in"), "{err}");
    }

    #[test]
    fn refuses_ids_that_are_not_ids() {
        assert!(rate("not an id", Rating::Like).is_err());
        assert!(set_in_playlist("a b", "dQw4w9WgXcQ", true).is_err());
        assert!(playlists("../x").is_err());
    }
}
