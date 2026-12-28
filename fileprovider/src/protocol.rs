//! Between the extension and the app: one JSON request per connection, one
//! JSON reply (`Reply`), on the socket `SOCKET` in the app group's folder.
//! One domain lists every drive (the drives folder, `ROOT`); a drive is a
//! folder of it, `<pair uuid>/`, and an item is `<pair uuid>/<node>`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The extension's bundle identifier.
pub const EXTENSION: &str = "rs.theca.computer.drive";
/// The developer's Team ID, which names the app group: given at build time
/// (`THECA_TEAM_ID`, by `ci/package.sh` from the signing identity), else the
/// placeholder every ad-hoc build shares (`ci/mac-app.sh`'s too), so that a
/// local build and a release never meet in one folder.
pub const TEAM: &str = match option_env!("THECA_TEAM_ID") {
    Some(team) => team,
    None => "ABCDE12345",
};
/// The app group the app and the extension both hold (an entitlement): its
/// folder, `~/Library/Group Containers/<it>`, is where they meet, so that the
/// app never reaches into the extension's sandbox (macOS asks at every start
/// whether it may "access data from other apps").
pub fn group() -> String {
    format!("{TEAM}.rs.theca.computer")
}
/// The socket's name in the group's folder.
pub const SOCKET: &str = "theca.sock";
/// The items in a page of changes or of a listing, when the system suggests no
/// size (theca/computer#200).
pub const PAGE: usize = 200;
/// The system's name for a domain's root item.
pub const ROOT: &str = "NSFileProviderRootContainerItemIdentifier";
/// The system's working set: what it asks changes for.
pub const WORKING_SET: &str = "NSFileProviderWorkingSetContainerItemIdentifier";
/// Finder's actions (the extension's `Info.plist`): Always Keep on This Mac,
/// and Free Up Space.
pub const KEEP: &str = "rs.theca.computer.drive.keep";
pub const FREE: &str = "rs.theca.computer.drive.free";

/// A domain by its identifier and its display name, which go together: macOS
/// takes the name a manager is built with as the domain's, and renames its
/// folder `Theca-<that name>` when it isn't the one the domain has
/// (theca/computer#129). `domain_of` makes it from the state, which gave the
/// name to `add`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub id: String,
    pub name: String,
}

/// What a listing's `next` page starts with, the last identifier sent after it.
pub const PAGE_PREFIX: &str = "n:";

/// The page of a listing the system asks for, when it is one of ours (the
/// `next` of a reply); anything else is its own first page
/// (`FPPageSortedByName`...).
pub fn page_of(page: &[u8]) -> Option<String> {
    std::str::from_utf8(page)
        .ok()
        .filter(|p| p.starts_with(PAGE_PREFIX))
        .map(str::to_owned)
}

/// How many items a page holds: what the system suggests (both suggestions are
/// optional in its protocol), else `PAGE`. It refuses a hundred times its
/// suggestion (theca/computer#200).
pub fn page_size(suggested: Option<isize>) -> usize {
    suggested
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0)
        .unwrap_or(PAGE)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "call", rename_all = "snake_case")]
pub enum Request {
    /// One item.
    Item { domain: String, id: String },
    /// A folder's items (`ROOT` for the root; the working set lists none:
    /// its changes say everything), `limit` at a time from `page` (the `next`
    /// of the reply before; anything else: the first). No `limit`: all of
    /// them, for an extension still running from before an update.
    List {
        domain: String,
        container: String,
        #[serde(default)]
        page: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// The anchor now.
    Anchor { domain: String },
    /// What changed past `anchor`, as the app gave it, `limit` at a time (no
    /// `limit`: `PAGE`).
    Changes {
        domain: String,
        anchor: String,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// An item's content (its version as the item shows it) written to
    /// `into`, a file the extension can read, then handed to the system.
    Fetch {
        domain: String,
        id: String,
        into: PathBuf,
    },
    /// A file or folder made locally; a file's content in `contents`.
    Create {
        domain: String,
        parent: String,
        name: String,
        folder: bool,
        contents: Option<PathBuf>,
    },
    /// An item changed locally: its content (on the version `base`), its
    /// name or folder, or its last use (Unix seconds).
    Modify {
        domain: String,
        id: String,
        base: Option<String>,
        name: Option<String>,
        parent: Option<String>,
        contents: Option<PathBuf>,
        used: Option<i64>,
    },
    /// An item deleted locally (to the server's trash, its children with it).
    Delete { domain: String, id: String },
    /// The system's materialized items (downloaded), all of them.
    Materialized { domain: String, ids: Vec<String> },
    /// Items kept on this Mac (Finder's Always Keep on This Mac), as `theca
    /// keep` does.
    Keep { domain: String, ids: Vec<String> },
    /// Items freed (Finder's Free Up Space), as `theca free` does: not kept
    /// anymore, their files evicted.
    Free { domain: String, ids: Vec<String> },
}

impl Request {
    pub fn domain(&self) -> &str {
        match self {
            Request::Item { domain, .. }
            | Request::List { domain, .. }
            | Request::Anchor { domain }
            | Request::Changes { domain, .. }
            | Request::Fetch { domain, .. }
            | Request::Create { domain, .. }
            | Request::Modify { domain, .. }
            | Request::Delete { domain, .. }
            | Request::Materialized { domain, .. }
            | Request::Keep { domain, .. }
            | Request::Free { domain, .. } => domain,
        }
    }
}

/// An item as the system shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub parent: String,
    pub name: String,
    pub folder: bool,
    pub size: u64,
    /// Its content's version (the server's); empty for a folder.
    pub version: String,
    /// Unix seconds.
    pub modified: Option<i64>,
    /// Kept downloaded (it, or a folder above it).
    pub kept: bool,
    /// Kept itself (not only through a folder above): what Free Up
    /// Space undoes.
    pub kept_itself: bool,
    /// Writable (a read-only library's aren't).
    pub writable: bool,
    /// A drive's folder, or the drives folder: it holds items, but is never
    /// renamed, moved, deleted nor kept itself (the library is the drive).
    #[serde(default)]
    pub fixed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Reply {
    Item(Item),
    Items {
        items: Vec<Item>,
        /// The next page, when there is one.
        #[serde(default)]
        next: Option<String>,
    },
    Anchor {
        anchor: String,
    },
    Changes {
        updated: Vec<Item>,
        deleted: Vec<String>,
        anchor: String,
        /// Whether more changes follow `anchor`.
        #[serde(default)]
        more: bool,
    },
    Done,
    Error {
        code: Code,
        message: String,
    },
}

/// What the extension tells the system when a call fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    NoSuchItem,
    /// Offline, or the app not answering: tried again by the system.
    ServerUnreachable,
    /// Refused for good (a read-only library, a name the server refuses).
    CannotSynchronize,
    /// The anchor isn't one this state gave (a state lost, made again): the
    /// system lists again.
    SyncAnchorExpired,
    NotAuthenticated,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a page this app made goes back to it: the system's own first
    /// pages, whatever they hold, start a listing.
    #[test]
    fn a_page_of_ours_is_told_from_the_systems() {
        let ours = "n:0190e6a0-0000-7000-8000-000000000001";
        assert_eq!(page_of(ours.as_bytes()).as_deref(), Some(ours));
        for theirs in [
            &b"FPPageSortedByName\x01340"[..],
            b"FPPageSortedByDate\x00",
            b"",
            b"\xff\xfe",
        ] {
            assert_eq!(page_of(theirs), None, "{theirs:?}");
        }
    }

    /// The system's suggestion, or `PAGE` when there is none, or a useless one.
    #[test]
    fn a_page_holds_what_the_system_suggests() {
        assert_eq!(page_size(Some(50)), 50);
        for none in [None, Some(0), Some(-1)] {
            assert_eq!(page_size(none), PAGE, "{none:?}");
        }
    }

    /// An extension or an app still running from before an update leaves the
    /// pages out, and both sides read it.
    #[test]
    fn a_message_without_pages_reads() {
        let read = |line: &str| serde_json::from_str::<Request>(line).unwrap();
        assert!(matches!(
            read(r#"{"call":"list","domain":"d","container":"c"}"#),
            Request::List {
                page: None,
                limit: None,
                ..
            }
        ));
        assert!(matches!(
            read(r#"{"call":"changes","domain":"d","anchor":""}"#),
            Request::Changes { limit: None, .. }
        ));
        let reply = r#"{"reply":"changes","updated":[],"deleted":[],"anchor":"a"}"#;
        assert!(matches!(
            serde_json::from_str::<Reply>(reply).unwrap(),
            Reply::Changes { more: false, .. }
        ));
        let reply = r#"{"reply":"items","items":[]}"#;
        assert!(matches!(
            serde_json::from_str::<Reply>(reply).unwrap(),
            Reply::Items { next: None, .. }
        ));
    }

    /// What goes over the socket reads back as it was.
    #[test]
    fn requests_and_replies_round_trip() {
        let request = Request::Modify {
            domain: "d".into(),
            id: "n".into(),
            base: Some("v".into()),
            name: None,
            parent: Some(ROOT.into()),
            contents: Some("/tmp/x".into()),
            used: Some(7),
        };
        let line = serde_json::to_string(&request).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), request);
        assert_eq!(request.domain(), "d");
        let reply = Reply::Error {
            code: Code::SyncAnchorExpired,
            message: "relist".into(),
        };
        let line = serde_json::to_string(&reply).unwrap();
        assert!(line.contains("\"sync_anchor_expired\""), "{line}");
        assert_eq!(serde_json::from_str::<Reply>(&line).unwrap(), reply);
    }
}
