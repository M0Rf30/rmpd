// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-client connection state
//!
//! This module manages state that is specific to each client connection,
//! including tag type masks and protocol feature negotiation.

use rmpd_core::config::HostPermission;
use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};

/// Every tag type the server supports. Order and membership must match
/// MPD's tag/Names.cxx table.
pub const ALL_TAG_TYPES: &[&str] = &[
    "Artist",
    "ArtistSort",
    "Album",
    "AlbumSort",
    "AlbumArtist",
    "AlbumArtistSort",
    "Title",
    "TitleSort",
    "Track",
    "Name",
    "Genre",
    "Mood",
    "Date",
    "OriginalDate",
    "Composer",
    "ComposerSort",
    "Performer",
    "Conductor",
    "Work",
    "Movement",
    "MovementNumber",
    "ShowMovement",
    "Ensemble",
    "Location",
    "Grouping",
    "Comment",
    "Disc",
    "DiscSubtitle",
    "Label",
    "MUSICBRAINZ_ARTISTID",
    "MUSICBRAINZ_ALBUMID",
    "MUSICBRAINZ_ALBUMARTISTID",
    "MUSICBRAINZ_TRACKID",
    "MUSICBRAINZ_RELEASETRACKID",
    "MUSICBRAINZ_WORKID",
    "MUSICBRAINZ_RELEASEGROUPID",
    "ReleaseType",
];

/// Resolve a client-supplied tag name (any case) to its canonical spelling
/// in [`ALL_TAG_TYPES`], like MPD's case-insensitive `tag_name_parse_i`.
pub fn canonical_tag_type(name: &str) -> Option<&'static str> {
    ALL_TAG_TYPES
        .iter()
        .copied()
        .find(|t| t.eq_ignore_ascii_case(name))
}

/// Monotonic source of per-connection ids (see `ConnectionState::id`).
static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

/// Permission level constants matching MPD's permission system.
pub const PERMISSION_NONE: u8 = 0;
pub const PERMISSION_READ: u8 = 1;
pub const PERMISSION_ADD: u8 = 2;
pub const PERMISSION_CONTROL: u8 = 4;
pub const PERMISSION_ADMIN: u8 = 8;
pub const PERMISSION_PLAYER: u8 = 16;
pub const PERMISSION_ALL: u8 =
    PERMISSION_READ | PERMISSION_ADD | PERMISSION_CONTROL | PERMISSION_ADMIN | PERMISSION_PLAYER;

/// Map a single MPD permission-string ("read"|"add"|"control"|"admin"|
/// "player") to its bitflag. Unknown names return `None` — validating that
/// every configured permission string is one of these five is
/// `rmpd_core::config`'s job at load time (Contract); this is purely the
/// string -> bit lookup MPD's `Permission.cxx` `permission_map` performs.
pub fn permission_from_str(name: &str) -> Option<u8> {
    match name {
        "read" => Some(PERMISSION_READ),
        "add" => Some(PERMISSION_ADD),
        "control" => Some(PERMISSION_CONTROL),
        "admin" => Some(PERMISSION_ADMIN),
        "player" => Some(PERMISSION_PLAYER),
        _ => None,
    }
}

/// Fold a list of permission-name strings into a bitmask, applying the
/// `control` implies `player` rule (see `grant_permissions`). Names that
/// don't map to a known permission are silently skipped — they were already
/// rejected at config-load time. Used both for a `PasswordEntry`'s
/// permission set and for the plain `Vec<String>` permission lists
/// (`default_permissions`, `local_permissions`, `HostPermission::permissions`).
pub fn permission_bits_from_names<S: AsRef<str>>(names: &[S]) -> u8 {
    let mut bits = PERMISSION_NONE;
    for name in names {
        if let Some(bit) = permission_from_str(name.as_ref()) {
            bits |= bit;
        }
    }
    if bits & PERMISSION_CONTROL != 0 {
        bits |= PERMISSION_PLAYER;
    }
    bits
}

/// A parsed `host_permissions` entry: an IP literal, optionally with a CIDR
/// prefix length (`192.168.1.0/24`, `fd00::/8`, `10.0.0.5`).
///
/// IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) are canonicalized to IPv4 on
/// both sides, so a dual-stack listener's IPv4 clients match IPv4 entries.
/// Hostnames are not supported: a name would need a DNS lookup per
/// connection, and trusting it would let whoever controls the reverse zone
/// pick the permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostMatcher {
    network: IpAddr,
    prefix: u8,
}

impl HostMatcher {
    /// Parse a `host_permissions` entry. The error string names the problem
    /// and is suitable for a config-validation message.
    pub fn parse(entry: &str) -> Result<Self, String> {
        let entry = entry.trim();
        let (addr_str, prefix_str) = match entry.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (entry, None),
        };
        let addr_str = addr_str
            .strip_prefix('[')
            .and_then(|a| a.strip_suffix(']'))
            .unwrap_or(addr_str);
        let parsed: IpAddr = addr_str.parse().map_err(|_| {
            format!("'{entry}' is not an IP address or CIDR range (hostnames are not supported)")
        })?;
        let mapped_v6 = matches!(parsed, IpAddr::V6(_)) && parsed.to_canonical().is_ipv4();
        let network = parsed.to_canonical();
        let max_prefix: u8 = if network.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix_str {
            None => max_prefix,
            Some(p) => {
                let n: u8 = p
                    .parse()
                    .map_err(|_| format!("'{entry}' has an invalid prefix length '{p}'"))?;
                // A prefix written against the IPv6 form of a mapped address
                // covers 96 extra leading bits.
                let n = if mapped_v6 {
                    n.checked_sub(96).ok_or_else(|| {
                        format!("'{entry}': prefix too short for an IPv4-mapped address")
                    })?
                } else {
                    n
                };
                if n > max_prefix {
                    return Err(format!("'{entry}' has a prefix length out of range"));
                }
                n
            }
        };
        Ok(Self { network, prefix })
    }

    /// Whether `ip` falls inside this entry. IPv4-mapped IPv6 peers are
    /// matched as IPv4.
    pub fn matches(&self, ip: IpAddr) -> bool {
        match (self.network, ip.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(peer)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                u32::from(net) & mask == u32::from(peer) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(peer)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                u128::from(net) & mask == u128::from(peer) & mask
            }
            _ => false,
        }
    }
}

/// Resolve the pre-auth (no `password` command issued yet) permission bits
/// for a newly accepted connection, in MPD's precedence order:
///
/// 1. `local_permissions`, if the connection came in over the local Unix
///    domain socket (`is_local`).
/// 2. The first `host_permissions` entry containing the peer's address (see
///    [`HostMatcher`]: IP literal or CIDR range), for remote (TCP)
///    connections. Entries that don't parse never match.
/// 3. `default_permissions`, if configured.
/// 4. `PERMISSION_ALL` when no password is configured at all (rmpd's
///    historical "wide open" default); otherwise `PERMISSION_NONE`, forcing
///    the client to authenticate via `password`.
pub fn resolve_initial_permissions(
    is_local: bool,
    peer_ip: Option<IpAddr>,
    local_permissions: Option<&[String]>,
    host_permissions: &[HostPermission],
    default_permissions: Option<&[String]>,
    any_password_configured: bool,
) -> u8 {
    if is_local && let Some(names) = local_permissions {
        return permission_bits_from_names(names);
    }
    if !is_local
        && let Some(ip) = peer_ip
        && let Some(entry) = host_permissions
            .iter()
            .find(|h| HostMatcher::parse(&h.host).is_ok_and(|m| m.matches(ip)))
    {
        return permission_bits_from_names(&entry.permissions);
    }
    if let Some(names) = default_permissions {
        return permission_bits_from_names(names);
    }
    if any_password_configured {
        PERMISSION_NONE
    } else {
        PERMISSION_ALL
    }
}

/// Per-client connection state
///
/// Each client connection maintains its own state for:
/// - Tag type filtering (which metadata tags to include in responses)
/// - Protocol feature negotiation (which MPD protocol features are enabled)
/// - Subscribed message channels
/// - Current partition (for multi-partition support)
#[derive(Debug, Clone)]
pub struct ConnectionState {
    /// Process-unique id of this connection. Keys the connection's entry in
    /// the `PartitionManager` client table.
    pub id: u64,

    /// Set of enabled tag types for this connection
    /// None means all tags are enabled (default)
    /// Some(set) means only tags in the set are enabled
    pub enabled_tags: Option<HashSet<String>>,

    /// Set of enabled protocol features for this connection
    /// None means all features are enabled (default)
    /// Some(set) means only features in the set are enabled
    pub enabled_features: Option<HashSet<String>>,

    /// Set of enabled string-normalization options for this connection
    /// (e.g. `strip_diacritics`). None means all are enabled; MPD starts
    /// with none enabled, so `ConnectionState::new()` uses `Some(empty)`.
    pub enabled_normalizations: Option<HashSet<String>>,

    /// Channels this client is subscribed to
    pub subscribed_channels: Vec<String>,

    /// Current partition for this connection (defaults to "default")
    pub current_partition: String,

    /// MPD permissions bitmask for this connection
    pub permissions: u8,

    /// Whether this connection came in over the local Unix domain socket.
    /// Mirrors MPD's `Client::IsLocal()` (true only when peer credentials
    /// are available, i.e. AF_UNIX — never for TCP, including loopback).
    /// Gates `config` and the `file://` line of `urlhandlers`.
    pub is_local: bool,

    /// Maximum size in bytes of a binary payload chunk (`albumart`,
    /// `readpicture`), settable via `binarylimit`. Matches MPD's
    /// `Client::binary_limit` default of 8192.
    pub binary_limit: u32,
}

impl ConnectionState {
    /// Create a new connection state with default settings
    ///
    /// By default, all tags and features are enabled, and the connection
    /// starts in the "default" partition
    pub fn new() -> Self {
        Self {
            id: NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed),
            enabled_tags: None,                           // All tags enabled
            enabled_features: Some(HashSet::new()),       // No protocol features enabled by default
            enabled_normalizations: Some(HashSet::new()), // None enabled by default
            subscribed_channels: Vec::new(),
            current_partition: "default".to_string(),
            permissions: PERMISSION_ALL,
            is_local: false,
            binary_limit: 8192,
        }
    }

    /// Subscribe to a channel
    pub fn subscribe(&mut self, channel: String) {
        if !self.subscribed_channels.contains(&channel) {
            self.subscribed_channels.push(channel);
        }
    }

    /// Unsubscribe from a channel
    pub fn unsubscribe(&mut self, channel: &str) {
        self.subscribed_channels.retain(|c| c != channel);
    }

    /// Get list of subscribed channels
    pub fn subscribed_channels(&self) -> &[String] {
        &self.subscribed_channels
    }

    /// Check whether the connection holds at least `required` permission bits.
    pub fn has_permission(&self, required: u8) -> bool {
        required == PERMISSION_NONE || (self.permissions & required) != 0
    }

    /// OR-in additional permission bits. For backwards compatibility with
    /// MPD 0.22 and older, `control` implies `player` (see Permission.cxx).
    pub fn grant_permissions(&mut self, perms: u8) {
        let mut perms = perms;
        if perms & PERMISSION_CONTROL != 0 {
            perms |= PERMISSION_PLAYER;
        }
        self.permissions |= perms;
    }

    /// Replace the connection's permission set outright, rather than
    /// OR-ing bits in. MPD's `password` command resets permissions to
    /// exactly the matched password entry's set (`Client::SetPermission`,
    /// not `AddPermission`); `control` still implies `player` for MPD 0.22
    /// compatibility.
    pub fn set_permissions(&mut self, perms: u8) {
        let mut perms = perms;
        if perms & PERMISSION_CONTROL != 0 {
            perms |= PERMISSION_PLAYER;
        }
        self.permissions = perms;
    }

    /// Check if a tag type is enabled for this connection
    pub fn is_tag_enabled(&self, tag: &str) -> bool {
        match &self.enabled_tags {
            None => true, // All tags enabled
            Some(tags) => tags.contains(tag),
        }
    }

    /// Check if a protocol feature is enabled for this connection
    pub fn is_feature_enabled(&self, feature: &str) -> bool {
        match &self.enabled_features {
            None => true, // All features enabled
            Some(features) => features.contains(feature),
        }
    }

    /// Enable all tag types
    pub fn enable_all_tags(&mut self) {
        self.enabled_tags = None;
    }

    /// Disable all tag types
    pub fn disable_all_tags(&mut self) {
        self.enabled_tags = Some(HashSet::new());
    }

    /// Enable specific tag types
    pub fn enable_tags(&mut self, tags: Vec<String>) {
        match &mut self.enabled_tags {
            None => {
                // Currently all enabled, need to create set with default tags + new tags
                let mut tag_set = Self::default_tags();
                tag_set.extend(tags);
                self.enabled_tags = Some(tag_set);
            }
            Some(tag_set) => {
                // Add to existing set
                tag_set.extend(tags);
            }
        }
    }

    /// Disable specific tag types
    pub fn disable_tags(&mut self, tags: Vec<String>) {
        match &mut self.enabled_tags {
            None => {
                // Currently all enabled, create set with all except specified
                let mut tag_set = Self::default_tags();
                for tag in tags {
                    tag_set.remove(&tag);
                }
                self.enabled_tags = Some(tag_set);
            }
            Some(tag_set) => {
                // Remove from existing set
                for tag in tags {
                    tag_set.remove(&tag);
                }
            }
        }
    }

    /// Reset specific tag types to default state
    pub fn reset_tags(&mut self, tags: Vec<String>) {
        // Reset means re-enable if they're in the default set
        match &mut self.enabled_tags {
            None => {
                // Already at default (all enabled)
            }
            Some(tag_set) => {
                let defaults = Self::default_tags();
                for tag in tags {
                    if defaults.contains(&tag) {
                        tag_set.insert(tag);
                    }
                }
            }
        }
    }

    /// Get the default set of tag types
    fn default_tags() -> HashSet<String> {
        // MPD default = All tags EXCEPT Comment (see Settings.cxx: All & ~TAG_COMMENT)
        ALL_TAG_TYPES
            .iter()
            .filter(|t| **t != "Comment")
            .map(|t| (*t).to_string())
            .collect()
    }

    /// Enable all protocol features
    pub fn enable_all_features(&mut self) {
        self.enabled_features = None;
    }
    /// Disable all protocol features
    pub fn disable_all_features(&mut self) {
        self.enabled_features = Some(HashSet::new());
    }

    /// Clear all protocol features (alias for disable_all)
    pub fn clear_features(&mut self) {
        self.enabled_features = Some(HashSet::new());
    }

    /// Set exactly these protocol features (replacing any existing set)
    pub fn set_features(&mut self, features: Vec<String>) {
        let mut feature_set = HashSet::new();
        feature_set.extend(features);
        self.enabled_features = Some(feature_set);
    }
    /// Enable specific protocol features
    pub fn enable_features(&mut self, features: Vec<String>) {
        match &mut self.enabled_features {
            None => {
                // Currently all enabled, create set with defaults + new features
                let mut feature_set = Self::default_features();
                feature_set.extend(features);
                self.enabled_features = Some(feature_set);
            }
            Some(feature_set) => {
                // Add to existing set
                feature_set.extend(features);
            }
        }
    }
    /// Disable specific protocol features
    pub fn disable_features(&mut self, features: Vec<String>) {
        match &mut self.enabled_features {
            None => {
                // Currently all enabled, create set with all except specified
                let mut feature_set = Self::default_features();
                for feature in features {
                    feature_set.remove(&feature);
                }
                self.enabled_features = Some(feature_set);
            }
            Some(feature_set) => {
                // Remove from existing set
                for feature in features {
                    feature_set.remove(&feature);
                }
            }
        }
    }

    /// Get the default set of protocol features (none enabled by default,
    /// matching MPD which starts with no protocol features active).
    fn default_features() -> HashSet<String> {
        HashSet::new()
    }

    /// Check if a string-normalization option is enabled for this connection
    pub fn is_normalization_enabled(&self, name: &str) -> bool {
        match &self.enabled_normalizations {
            None => true,
            Some(names) => names.contains(name),
        }
    }

    /// Disable all string-normalization options (`stringnormalization clear`)
    pub fn clear_normalizations(&mut self) {
        self.enabled_normalizations = Some(HashSet::new());
    }

    /// Set exactly these string-normalization options (`stringnormalization all`)
    pub fn set_normalizations(&mut self, names: Vec<String>) {
        self.enabled_normalizations = Some(names.into_iter().collect());
    }

    /// Enable specific string-normalization options
    pub fn enable_normalizations(&mut self, names: Vec<String>) {
        self.enabled_normalizations
            .get_or_insert_with(HashSet::new)
            .extend(names);
    }

    /// Disable specific string-normalization options
    pub fn disable_normalizations(&mut self, names: Vec<String>) {
        let set = self.enabled_normalizations.get_or_insert_with(HashSet::new);
        for name in names {
            set.remove(&name);
        }
    }
}

impl Default for ConnectionState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_connection_state() {
        let state = ConnectionState::new();
        assert!(state.is_tag_enabled("Artist"));
        assert!(!state.is_feature_enabled("binary"));
    }

    #[test]
    fn test_disable_all_tags() {
        let mut state = ConnectionState::new();
        state.disable_all_tags();
        assert!(!state.is_tag_enabled("Artist"));
    }

    #[test]
    fn test_enable_specific_tags() {
        let mut state = ConnectionState::new();
        state.disable_all_tags();
        state.enable_tags(vec!["Artist".to_string(), "Title".to_string()]);
        assert!(state.is_tag_enabled("Artist"));
        assert!(state.is_tag_enabled("Title"));
        assert!(!state.is_tag_enabled("Album"));
    }

    #[test]
    fn test_disable_specific_tags() {
        let mut state = ConnectionState::new();
        state.disable_tags(vec!["Artist".to_string()]);
        assert!(!state.is_tag_enabled("Artist"));
        assert!(state.is_tag_enabled("Title"));
    }

    #[test]
    fn test_enable_all_features() {
        let mut state = ConnectionState::new();
        state.disable_all_features();
        assert!(!state.is_feature_enabled("binary"));
        state.enable_all_features();
        assert!(state.is_feature_enabled("binary"));
    }

    #[test]
    fn test_enable_specific_features() {
        let mut state = ConnectionState::new();
        state.disable_all_features();
        state.enable_features(vec!["binary".to_string()]);
        assert!(state.is_feature_enabled("binary"));
        assert!(!state.is_feature_enabled("idle"));
    }

    #[test]
    fn test_control_implies_player() {
        // MPD 0.22 backwards compatibility: granting `control` also grants
        // `player` (see Permission.cxx::parsePermissions).
        let mut state = ConnectionState::new();
        state.permissions = PERMISSION_NONE;
        state.grant_permissions(PERMISSION_CONTROL);
        assert!(state.has_permission(PERMISSION_CONTROL));
        assert!(state.has_permission(PERMISSION_PLAYER));
    }

    #[test]
    fn test_permission_all_includes_player() {
        let state = ConnectionState::new();
        assert!(state.has_permission(PERMISSION_PLAYER));
        assert_eq!(
            PERMISSION_ALL,
            PERMISSION_READ
                | PERMISSION_ADD
                | PERMISSION_CONTROL
                | PERMISSION_ADMIN
                | PERMISSION_PLAYER
        );
    }

    #[test]
    fn test_permission_from_str_mapping() {
        assert_eq!(permission_from_str("read"), Some(PERMISSION_READ));
        assert_eq!(permission_from_str("add"), Some(PERMISSION_ADD));
        assert_eq!(permission_from_str("control"), Some(PERMISSION_CONTROL));
        assert_eq!(permission_from_str("admin"), Some(PERMISSION_ADMIN));
        assert_eq!(permission_from_str("player"), Some(PERMISSION_PLAYER));
        assert_eq!(permission_from_str("bogus"), None);
    }

    #[test]
    fn test_permission_bits_from_names_control_implies_player() {
        let bits = permission_bits_from_names(&["read".to_string(), "control".to_string()]);
        assert_eq!(
            bits,
            PERMISSION_READ | PERMISSION_CONTROL | PERMISSION_PLAYER
        );
    }

    #[test]
    fn test_permission_bits_from_names_ignores_unknown() {
        let bits = permission_bits_from_names(&["read".to_string(), "bogus".to_string()]);
        assert_eq!(bits, PERMISSION_READ);
    }

    #[test]
    fn test_resolve_initial_permissions_precedence() {
        let host_perms = vec![HostPermission {
            host: "10.0.0.5".to_string(),
            permissions: vec!["read".to_string()],
        }];
        let local_perms = vec!["admin".to_string()];
        let default_perms = vec!["add".to_string()];

        // Local connection: local_permissions wins even though
        // host_permissions/default_permissions are also configured.
        assert_eq!(
            resolve_initial_permissions(
                true,
                None,
                Some(local_perms.as_slice()),
                &host_perms,
                Some(default_perms.as_slice()),
                true,
            ),
            PERMISSION_ADMIN
        );

        // Remote connection matching a host entry: host_permissions wins
        // over default_permissions.
        assert_eq!(
            resolve_initial_permissions(
                false,
                Some("10.0.0.5".parse().unwrap()),
                Some(local_perms.as_slice()),
                &host_perms,
                Some(default_perms.as_slice()),
                true,
            ),
            PERMISSION_READ
        );

        // Remote connection with no matching host entry: falls back to
        // default_permissions.
        assert_eq!(
            resolve_initial_permissions(
                false,
                Some("10.0.0.9".parse().unwrap()),
                Some(local_perms.as_slice()),
                &host_perms,
                Some(default_perms.as_slice()),
                true,
            ),
            PERMISSION_ADD
        );

        // Nothing configured at all and no password: historical wide-open
        // default.
        assert_eq!(
            resolve_initial_permissions(false, None, None, &[], None, false),
            PERMISSION_ALL
        );

        // A password is configured but no default_permissions: unauthenticated
        // clients get nothing until they `password` in.
        assert_eq!(
            resolve_initial_permissions(false, None, None, &[], None, true),
            PERMISSION_NONE
        );
    }

    #[test]
    fn test_host_matcher_cidr_and_literal() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let lan = HostMatcher::parse("192.168.1.0/24").unwrap();
        assert!(lan.matches(ip("192.168.1.77")));
        assert!(!lan.matches(ip("192.168.2.77")));
        assert!(!lan.matches(ip("::1")));

        let single = HostMatcher::parse("10.0.0.5").unwrap();
        assert!(single.matches(ip("10.0.0.5")));
        assert!(!single.matches(ip("10.0.0.6")));

        let v6 = HostMatcher::parse("fd00::/8").unwrap();
        assert!(v6.matches(ip("fd12:3456::1")));
        assert!(!v6.matches(ip("fe80::1")));

        let all = HostMatcher::parse("0.0.0.0/0").unwrap();
        assert!(all.matches(ip("203.0.113.9")));
    }

    #[test]
    fn test_host_matcher_ipv4_mapped_peer_matches_ipv4_entry() {
        // A dual-stack `::` listener reports IPv4 clients as ::ffff:a.b.c.d.
        let lan = HostMatcher::parse("192.168.1.0/24").unwrap();
        assert!(lan.matches("::ffff:192.168.1.9".parse().unwrap()));
        assert!(!lan.matches("::ffff:10.0.0.1".parse().unwrap()));

        // A mapped entry matches plain IPv4 peers, with /96+n meaning /n.
        let mapped = HostMatcher::parse("::ffff:192.168.1.0/120").unwrap();
        assert!(mapped.matches("192.168.1.200".parse().unwrap()));
        assert!(!mapped.matches("192.168.2.1".parse().unwrap()));
    }

    #[test]
    fn test_host_matcher_rejects_bad_entries() {
        for bad in ["example.com", "192.168.1.0/33", "::1/129", "10.0.0.0/x", ""] {
            assert!(HostMatcher::parse(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn test_resolve_initial_permissions_cidr_host_entry() {
        let host_perms = vec![HostPermission {
            host: "192.168.1.0/24".to_string(),
            permissions: vec!["read".to_string()],
        }];
        let default_perms = vec!["admin".to_string()];
        // The restricting CIDR entry applies to a mapped IPv4 peer too, so it
        // can't be bypassed by the more permissive default.
        assert_eq!(
            resolve_initial_permissions(
                false,
                Some("::ffff:192.168.1.50".parse().unwrap()),
                None,
                &host_perms,
                Some(default_perms.as_slice()),
                false,
            ),
            PERMISSION_READ
        );
    }

    #[test]
    fn test_default_tags_cover_every_tag_but_comment() {
        let mut state = ConnectionState::new();
        state.disable_tags(vec!["Artist".to_string()]);
        for tag in ALL_TAG_TYPES {
            assert_eq!(
                state.is_tag_enabled(tag),
                *tag != "Comment" && *tag != "Artist",
                "{tag}"
            );
        }
    }

    #[test]
    fn test_connection_ids_are_unique() {
        assert_ne!(ConnectionState::new().id, ConnectionState::new().id);
    }
}
