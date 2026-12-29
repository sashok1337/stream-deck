//! Treat event fields as untrusted text. Only a validated join URL crosses the
//! launch boundary. Keep links out of Debug, diagnostic messages and argv.
use super::Provider;
use block2::RcBlock;
use chrono::DateTime;
use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration};
use objc2_foundation::{NSArray, NSError, NSString, NSURL};
use percent_encoding::percent_decode_str;
use std::{
    borrow::Cow,
    sync::mpsc,
    time::{Duration, Instant, SystemTime},
};
use url::Url;

#[derive(Clone, PartialEq, Eq)]
pub struct JoinLink {
    pub provider: Provider,
    url: Url,
}

impl JoinLink {
    // Only for local deduplication. Never include a passcode or query context.
    pub fn identity(&self) -> String {
        let path = percent_decode_str(self.url.path().trim_end_matches('/')).decode_utf8_lossy();
        if self.provider == Provider::Zoom && path.starts_with("/j/") {
            // Regional and vanity domains can address the same numeric room.
            return format!("zoom.us{path}");
        }
        format!("{}{path}", self.url.host_str().unwrap_or_default())
    }
}

fn zoom_host(host: &str) -> bool {
    host == "zoom.us"
        || host.strip_suffix(".zoom.us").is_some_and(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}

fn zoom_join(kind: &str, room: &str) -> bool {
    match kind {
        "j" => (9..=11).contains(&room.len()) && room.bytes().all(|c| c.is_ascii_digit()),
        "my" => {
            (5..=40).contains(&room.len())
                && room.as_bytes()[0].is_ascii_alphabetic()
                && room.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.')
                && !room.ends_with('.')
                && !room.contains("..")
        }
        _ => false,
    }
}

fn meet_code(code: &str) -> bool {
    code.len() == 12
        && code.bytes().enumerate().all(|(i, c)| {
            if i == 3 || i == 8 {
                c == b'-'
            } else {
                c.is_ascii_lowercase()
            }
        })
}

fn teams_thread(raw: &str) -> bool {
    let Ok(decoded) = percent_decode_str(raw).decode_utf8() else {
        return false;
    };
    let Some((id, domain)) = decoded.strip_prefix("19:").and_then(|s| s.split_once('@')) else {
        return false;
    };
    matches!(domain, "thread.v2" | "thread.tacv2" | "thread.skype")
        && !id.is_empty()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_+=".contains(&c))
}

fn https(raw: &str) -> Option<Url> {
    if raw.len() > 16_384
        || !raw.get(..8)?.eq_ignore_ascii_case("https://")
        || raw.contains('\\')
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    // Refuse credentials, unusual ports, encoded hostnames, backslashes and
    // path traversal even when a URL parser would transparently normalize them.
    let host = url.host_str()?;
    let (authority, tail) = raw[8..].split_once('/')?;
    if !authority
        .strip_suffix(":443")
        .unwrap_or(authority)
        .eq_ignore_ascii_case(host)
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path().strip_prefix('/')? != tail.split(['?', '#']).next()?
    {
        return None;
    }
    Some(url)
}

fn parse(token: &str) -> Option<JoinLink> {
    // Decode whole encoded URLs only until the scheme is visible. Decoding an
    // ordinary URL in full would corrupt Teams' encoded context and Safe Links.
    let mut raw = Cow::Borrowed(token);
    for _ in 0..2 {
        if raw
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        {
            break;
        }
        if !raw.contains('%') {
            return None;
        }
        raw = Cow::Owned(percent_decode_str(&raw).decode_utf8().ok()?.into_owned());
    }
    let mut url = https(&raw)?;
    // Resolve only known wrappers locally, then validate the final destination
    // as strictly as a direct link. No HTTP requests during discovery.
    for _ in 0..2 {
        let host = url.host_str()?;
        let param = if host == "safelinks.protection.outlook.com"
            || host.ends_with(".safelinks.protection.outlook.com")
        {
            "url"
        } else if matches!(host, "www.google.com" | "google.com") && url.path() == "/url" {
            "q"
        } else {
            break;
        };
        let destination = {
            let mut query = url.query_pairs().filter(|(k, _)| k == param);
            let (_, value) = query.next()?;
            if query.next().is_some() {
                return None;
            }
            value.into_owned()
        };
        url = https(&destination)?;
    }
    let path = url.path().strip_suffix('/').unwrap_or(url.path());
    let provider = match (
        url.host_str()?,
        path.split('/').collect::<Vec<_>>().as_slice(),
    ) {
        ("meet.google.com", ["", code]) if meet_code(code) => Provider::Meet,
        (host, ["", kind, room]) if zoom_host(host) && zoom_join(kind, room) => Provider::Zoom,
        ("teams.microsoft.com" | "teams.live.com", ["", "meet", id])
            if !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()) =>
        {
            Provider::Teams
        }
        ("teams.microsoft.com", ["", "l", "meetup-join", thread, seq])
            if teams_thread(thread)
                && !seq.is_empty()
                && seq.bytes().all(|c| c.is_ascii_digit()) =>
        {
            Provider::Teams
        }
        _ => return None,
    };
    // These are pre-join destinations only. Reject requests for a particular
    // device state, automated join or redirection instead of forwarding them.
    if url.query_pairs().any(|(key, _)| {
        matches!(
            key.to_ascii_lowercase().replace(['-', '_'], "").as_str(),
            "autojoin"
                | "zak"
                | "action"
                | "startmeeting"
                | "joinbeforehost"
                | "startvideo"
                | "startaudio"
                | "skipprejoin"
                | "joinnow"
                | "camera"
                | "microphone"
                | "video"
                | "audio"
                | "redirect"
                | "redirecturi"
                | "returnurl"
        )
    }) {
        return None;
    }
    Some(JoinLink { provider, url })
}

pub(super) fn delimiter(c: char) -> bool {
    c.is_whitespace() || "<>\"'‘’“”".contains(c)
}

pub fn extract(text: &str) -> Option<JoinLink> {
    let decoded = html_escape::decode_html_entities(text);
    decoded.split(delimiter).find_map(|part| {
        // Calendar clients sometimes leave [title](destination) Markdown.
        let part = part
            .split_once("](")
            .filter(|(label, _)| !label.contains("://"))
            .map_or(part, |(_, url)| url);
        let part = part.trim_start_matches(['(', '[', '{']);
        let part = if part
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("href="))
        {
            &part[5..]
        } else {
            part
        };
        let candidate = part.trim_end_matches(['.', ',', ';', ':', '!', ')', ']', '}', '…']);
        if candidate.len() > 16_384 || !candidate.starts_with(['h', 'H', '%']) {
            return None;
        }
        parse(candidate)
    })
}

const CALENDAR: &str = "com.apple.iCal";
const ZOOM: &str = "us.zoom.xos";

// Build the handoff ourselves from a validated HTTPS invitation. Never accept
// custom schemes from event text or copy arbitrary client commands into Zoom.
pub(super) fn zoom_native(link: &JoinLink) -> Option<Url> {
    if link.provider != Provider::Zoom {
        return None;
    }
    let id = link.url.path().strip_prefix("/j/")?.trim_end_matches('/');
    let mut native = Url::parse("zoommtg://zoom.us/join").ok()?;
    native.query_pairs_mut().append_pair("confno", id);
    let mut tokens = link.url.query_pairs().filter(|(k, _)| k == "pwd");
    if let Some((_, token)) = tokens.next() {
        // Preserve the invitation's embedded token as a single encoded value.
        // Leave nonstandard or ambiguous invitations to Zoom's HTTPS handler.
        if tokens.next().is_some()
            || token.is_empty()
            || !token
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.~+/=".contains(&c))
        {
            return None;
        }
        native.query_pairs_mut().append_pair("pwd", &token);
    }
    Some(native)
}

fn calendar_url(date: i64, id: &str) -> Option<String> {
    if id.is_empty()
        || id.len() > 256
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return None;
    }
    let date = DateTime::from_timestamp(date, 0)?.format("%Y%m%dT%H%M%SZ");
    Some(format!(
        "ical://ekevent/{date}/{id}?method=show&options=more"
    ))
}

// A single budget includes thread scheduling, app discovery, and all
// fallbacks. Wall time also counts sleep on macOS.
pub(super) struct Deadline {
    start: Instant,
    wall: SystemTime,
}

impl Deadline {
    pub(super) fn new() -> Self {
        Self {
            start: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    fn remaining(&self) -> Result<Duration, ()> {
        let elapsed = self
            .start
            .elapsed()
            .max(self.wall.elapsed().map_err(|_| ())?);
        Duration::from_secs(3)
            .checked_sub(elapsed)
            .filter(|d| !d.is_zero())
            .ok_or(())
    }

    fn dispatch<T>(&self, valid: impl FnOnce() -> bool, send: impl FnOnce() -> T) -> Result<T, ()> {
        if !valid() {
            return Err(());
        }
        self.remaining()?;
        Ok(send())
    }
}

// Called on the launch worker only. NSWorkspace copies its completion block,
// which owns only the sender, and invokes it on a concurrent queue. A timeout
// means delivery is uncertain, so never open a second client in that case.
fn launch(
    workspace: &NSWorkspace,
    bundle: Option<&str>,
    raw: Option<&str>,
    deadline: &Deadline,
    valid: &impl Fn() -> bool,
) -> Result<bool, ()> {
    deadline.remaining()?;
    let app = if let Some(id) = bundle {
        let Some(app) = workspace.URLForApplicationWithBundleIdentifier(&NSString::from_str(id))
        else {
            return Ok(false);
        };
        Some(app)
    } else {
        None
    };
    let config = NSWorkspaceOpenConfiguration::configuration();
    config.setPromptsUserIfNeeded(false);
    config.setAddsToRecentItems(false);
    let (tx, rx) = mpsc::channel();
    let done = RcBlock::new(move |app: *mut NSRunningApplication, error: *mut NSError| {
        let _ = tx.send(!app.is_null() && error.is_null());
    });
    if let Some(raw) = raw {
        let Some(url) = NSURL::URLWithString(&NSString::from_str(raw)) else {
            return Ok(false);
        };
        if let Some(app) = app {
            if objc2::available!(macos = 12.0)
                && !workspace
                    .URLsForApplicationsToOpenURL(&url)
                    .containsObject(&app)
            {
                return Ok(false);
            }
            let urls = NSArray::from_slice(&[&*url]);
            deadline.dispatch(valid, || {
                workspace.openURLs_withApplicationAtURL_configuration_completionHandler(
                    &urls,
                    &app,
                    &config,
                    Some(&done),
                )
            })?;
        } else {
            deadline.dispatch(valid, || {
                workspace.openURL_configuration_completionHandler(&url, &config, Some(&done))
            })?;
        }
    } else if let Some(app) = app {
        deadline.dispatch(valid, || {
            workspace.openApplicationAtURL_configuration_completionHandler(
                &app,
                &config,
                Some(&done),
            )
        })?;
    } else {
        return Ok(false);
    }
    rx.recv_timeout(deadline.remaining()?).map_err(|_| ())
}

pub fn open(
    link: Option<&JoinLink>,
    date: Option<(i64, &str)>,
    prefer_native: bool,
    preferred_browser: &str,
    deadline: Deadline,
    valid: impl Fn() -> bool,
) -> bool {
    autoreleasepool(|_| {
        let workspace = NSWorkspace::sharedWorkspace();
        route(
            link,
            date,
            prefer_native,
            preferred_browser,
            |bundle, raw| launch(&workspace, bundle, raw, &deadline, &valid),
        )
    })
    .unwrap_or(false)
}

fn route(
    link: Option<&JoinLink>,
    date: Option<(i64, &str)>,
    prefer_native: bool,
    preferred_browser: &str,
    mut send: impl FnMut(Option<&str>, Option<&str>) -> Result<bool, ()>,
) -> Result<bool, ()> {
    let Some(link) = link else {
        if let Some((date, id)) = date
            && let Some(url) = calendar_url(date, id)
            && send(Some(CALENDAR), Some(&url))?
        {
            return Ok(true);
        }
        return send(Some(CALENDAR), None);
    };
    let original = link.url.as_str();
    if link.provider == Provider::Teams && prefer_native {
        let native = original.replacen("https:", "msteams:", 1);
        for bundle in ["com.microsoft.teams2", "com.microsoft.teams"] {
            if send(Some(bundle), Some(&native))? {
                return Ok(true);
            }
        }
    }
    if prefer_native
        && let Some(native) = zoom_native(link)
        && send(Some(ZOOM), Some(native.as_str()))?
    {
        return Ok(true);
    }
    if matches!(link.provider, Provider::Meet | Provider::Zoom)
        && preferred_browser != "default"
        && send(Some(preferred_browser), Some(original))?
    {
        return Ok(true);
    }
    send(None, Some(original))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zoom_links_use_only_validated_https_prejoin_routes() {
        let direct = extract(
            "Join Zoom Meeting: https://us02web.zoom.us/j/12345678901?pwd=sample&amp;omn=1234.",
        )
        .unwrap();
        assert_eq!(direct.provider, Provider::Zoom);
        assert_eq!(direct.identity(), "zoom.us/j/12345678901");
        let wrapped = extract(r#"<a href="https://www.google.com/url?q=https%3A%2F%2Fcompany.zoom.us%2Fj%2F12345678901%3Fpwd%3Ddemo&amp;source=calendar">Join</a>"#).unwrap();
        assert!(direct.identity() == wrapped.identity());
        assert_eq!(
            extract("https://zoom.us/my/example.room").unwrap().provider,
            Provider::Zoom
        );
        let result = route(Some(&direct), None, false, "default", |app, url| {
            assert!(app.is_none());
            assert!(url == Some("https://us02web.zoom.us/j/12345678901?pwd=sample&omn=1234"));
            Ok(true)
        });
        assert_eq!(result, Ok(true));
        for bad in [
            "https://notzoom.us/j/12345678901",
            "https://zoom.us.example.org/j/12345678901",
            "https://zoom.us@evil.example/j/12345678901",
            "https://us02web.zoom.us/s/12345678901",
            "https://zoom.us/j/12345678901?zak=example",
            "https://zoom.us/j/12345678901?autoJoin=1",
            "https://zoom.us/j/12345678901/extra",
            "https://zoom.us/j/123456789012",
            "https://zoom.us/j/12",
            "https://zoom.us/my/..",
            "https://zoom.us/meeting/register/demo",
            "zoommtg://zoom.us/join?confno=12345678901",
            "https://www.google.com/url?q=https%3A%2F%2Fzoom.us.evil.example%2Fj%2F12345678901",
        ] {
            assert!(extract(bad).is_none());
        }
    }
    #[test]
    fn zoom_native_handoff_is_pinned_and_rebuilds_parameters() {
        let link = extract("https://us02web.zoom.us/j/12345678901/?pwd=a%2Bb%2Fc%3D&amp;omn=123&amp;confno=111111111&amp;uname=other").unwrap();
        let mut calls = 0;
        let result = route(Some(&link), None, true, "com.apple.Safari", |app, raw| {
            calls += 1;
            assert_eq!(app, Some("us.zoom.xos"));
            assert!(raw == Some("zoommtg://zoom.us/join?confno=12345678901&pwd=a%2Bb%2Fc%3D"));
            Ok(true)
        });
        assert_eq!((calls, result), (1, Ok(true)));
        let basic = extract("https://zoom.us/j/123456789").unwrap();
        assert!(zoom_native(&basic).unwrap().as_str() == "zoommtg://zoom.us/join?confno=123456789");
    }

    #[test]
    fn zoom_falls_back_on_rejection_but_not_timeout() {
        let link = extract("https://company.zoom.us/j/12345678901?pwd=example&omn=123").unwrap();
        let mut calls = vec![];
        let result = route(Some(&link), None, true, "com.apple.Safari", |app, raw| {
            calls.push(app.map(str::to_owned));
            if app == Some(ZOOM) {
                return Ok(false);
            }
            assert!(raw == Some(link.url.as_str()));
            Ok(true)
        });
        assert_eq!(result, Ok(true));
        assert_eq!(
            calls,
            [Some(ZOOM.to_owned()), Some("com.apple.Safari".into())]
        );
        let result = route(Some(&link), None, true, "default", |app, _| {
            assert_eq!(app, Some(ZOOM));
            Err(())
        });
        assert_eq!(result, Err(()));
        for raw in [
            "https://zoom.us/my/example.room",
            "https://zoom.us/j/12345678901?pwd=one&pwd=two",
            "https://zoom.us/j/12345678901?pwd=token%26action%3Dstart",
        ] {
            let link = extract(raw).unwrap();
            assert_eq!(
                route(Some(&link), None, true, "default", |app, url| {
                    assert!(app.is_none() && url == Some(raw));
                    Ok(true)
                }),
                Ok(true)
            );
        }
    }

    #[test]
    fn recognizes_teams_thread_and_short_links() {
        let thread=extract("Invitation (https://teams.microsoft.com/l/meetup-join/19%3ameeting_Ab-Cd123%40thread.v2/0?context=%7B%22Tid%22%3A%22abc%22%7D).").unwrap();
        assert_eq!(thread.provider, Provider::Teams);
        assert!(thread.url.as_str().ends_with("%7D"));
        let same =
            extract("https://teams.microsoft.com/l/meetup-join/19:meeting_Ab-Cd123@thread.v2/0")
                .unwrap();
        assert!(same.identity() == thread.identity());
        for host in ["teams.microsoft.com", "teams.live.com"] {
            let short = extract(&format!("https://{host}/meet/1234567890123?p=sample")).unwrap();
            assert_eq!(short.provider, Provider::Teams);
            assert!(!short.identity().contains("sample"));
        }
    }

    #[test]
    fn selects_join_links_in_html_and_encoded_text() {
        let html = r#"<a href="https://teams.microsoft.com/meetingOptions/?id=abc">Options</a>
        <a href="https&#58;//meet.google.com/abc-defg-hij?authuser=1&amp;hs=123">Join</a>"#;
        let found = extract(html).unwrap();
        assert_eq!(found.provider, Provider::Meet);
        assert!(found.url.query() == Some("authuser=1&hs=123"));
        assert!(
            extract("Join: https%3A%2F%2Fmeet.google.com%2Fabc-defg-hij,")
                .unwrap()
                .identity()
                == found.identity()
        );
        assert_eq!(
            extract("HTTPS://MEET.GOOGLE.COM/abc-defg-hij/")
                .unwrap()
                .provider,
            Provider::Meet
        );
    }

    #[test]
    fn unwraps_only_validated_safe_links() {
        let safe = "https://nam01.safelinks.protection.outlook.com/?url=https%3A%2F%2Fteams.microsoft.com%2Fmeet%2F123456789%3Fp%3Ddemo%26x%3D2&amp;data=wrapper";
        let found = extract(safe).unwrap();
        assert_eq!(found.provider, Provider::Teams);
        assert!(found.url.query() == Some("p=demo&x=2"));
        assert!(extract(&safe.replace(".outlook.com/", ".outlook.com.evil.example/")).is_none());
        assert!(extract(&safe.replace("teams.microsoft.com", "example.org")).is_none());
        assert!(extract(&format!("{safe}&url=https://meet.google.com/abc-defg-hij")).is_none());
    }

    #[test]
    fn refuses_unsupported_and_ambiguous_destinations() {
        for value in [
            "http://meet.google.com/abc-defg-hij",
            "msteams://teams.microsoft.com/meet/123456",
            "https://meet.google.com.evil.example/abc-defg-hij",
            "https://meet.google.com@evil.example/abc-defg-hij",
            "https://evil.example@meet.google.com/abc-defg-hij",
            "https://meet.google.com:444/abc-defg-hij",
            "https://meet.google.com/bad/../abc-defg-hij",
            "https://meet.google.com/abc-defg-hij/evil",
            "https://meet.google.com/abc-defg-hi1",
            "https://teams.microsoft.com/meet/options",
            "https://teams.microsoft.com/meet/123?autoJoin=true",
            "https://teams.live.com/meet/123%2Ffoo",
            "https://teams.microsoft.com/l/meetup-join/19%3ameeting_A%2Ffoo%40thread.v2/0",
            "https://evil.example/?next=https://meet.google.com/abc-defg-hij",
            "file:///tmp/other",
        ] {
            assert!(extract(value).is_none());
        }
    }
    #[test]
    fn native_routes_fall_back_to_the_same_validated_link() {
        let teams =
            extract("[Join](https://teams.microsoft.com/meet/1234567890123?p=sample)").unwrap();
        let mut attempts = 0;
        let result = route(Some(&teams), None, true, "default", |bundle, url| {
            attempts += 1;
            if bundle.is_some() {
                assert!(
                    url.unwrap()
                        .starts_with("msteams://teams.microsoft.com/meet/")
                );
                Ok(false)
            } else {
                assert!(url == Some(teams.url.as_str()));
                Ok(true)
            }
        });
        assert_eq!(result, Ok(true));
        assert_eq!(attempts, 3);
        let meet = extract("https://meet.google.com/abc-defg-hij").unwrap();
        let result = route(
            Some(&meet),
            None,
            true,
            "com.apple.Safari",
            |bundle, url| {
                assert_eq!(bundle, Some("com.apple.Safari"));
                assert!(url == Some(meet.url.as_str()));
                Ok(true)
            },
        );
        assert_eq!(result, Ok(true));
    }

    #[test]
    fn rejected_native_launch_cannot_fall_back_after_expiry_or_cancellation() {
        let link = extract("https://zoom.us/j/123456789").unwrap();
        for expire in [false, true] {
            let mut deadline = Deadline::new();
            let mut current = true;
            let mut calls = 0;
            let result = route(Some(&link), None, true, "default", |app, _| {
                let sent = deadline.dispatch(
                    || current,
                    || {
                        assert_eq!(app, Some(ZOOM));
                        calls += 1;
                        false
                    },
                )?;
                if expire {
                    deadline.wall -= Duration::from_secs(4);
                } else {
                    current = false;
                }
                Ok(sent)
            });
            assert_eq!(result, Err(()));
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn timeout_never_causes_duplicate_opens() {
        let mut attempts = 0;
        let result = route(
            None,
            Some((0, "fixture-id")),
            true,
            "default",
            |bundle, url| {
                attempts += 1;
                assert_eq!(bundle, Some(CALENDAR));
                assert!(url.unwrap().starts_with("ical://ekevent/"));
                Err(())
            },
        );
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }

    #[test]
    fn calendar_navigation_uses_only_local_identifier_and_utc_date() {
        assert_eq!(
            calendar_url(0, "fixture-id").unwrap(),
            "ical://ekevent/19700101T000000Z/fixture-id?method=show&options=more"
        );
        assert!(calendar_url(0, "../malformed?id=x").is_none());
    }
}
