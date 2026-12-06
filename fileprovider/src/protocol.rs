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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "call", rename_all = "snake_case")]
pub enum Request {
    /// One item.
    Item { domain: String, id: String },
    /// A folder's items (`ROOT` for the root; the working set lists none:
    /// its changes say everything).
    List { domain: String, container: String },
    /// The anchor now: every drive's counter.
    Anchor { domain: String },
    /// What changed past `anchor`, as the app gave it.
    Changes { domain: String, anchor: String },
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
    },
    Anchor {
        anchor: String,
    },
    Changes {
        updated: Vec<Item>,
        deleted: Vec<String>,
        anchor: String,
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
