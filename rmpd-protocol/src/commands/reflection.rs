// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! MPD protocol reflection and introspection command handlers
//!
//! These commands allow clients to query the server's capabilities,
//! supported commands, tag types, decoders, and URL handlers.

use crate::connection::{
    ALL_TAG_TYPES, ConnectionState, PERMISSION_ADD, PERMISSION_ADMIN, PERMISSION_CONTROL,
    PERMISSION_NONE, PERMISSION_PLAYER, PERMISSION_READ,
};
use crate::response::ResponseBuilder;

const COMMAND_PERMISSIONS: &[(&str, u8)] = &[
    ("add", PERMISSION_ADD),
    ("addid", PERMISSION_ADD),
    ("addtagid", PERMISSION_ADD),
    ("albumart", PERMISSION_READ),
    ("binarylimit", PERMISSION_NONE),
    ("channels", PERMISSION_READ),
    ("clear", PERMISSION_PLAYER),
    ("clearerror", PERMISSION_PLAYER),
    ("cleartagid", PERMISSION_ADD),
    ("close", PERMISSION_NONE),
    ("commands", PERMISSION_NONE),
    ("config", PERMISSION_ADMIN),
    ("consume", PERMISSION_PLAYER),
    ("count", PERMISSION_READ),
    ("crossfade", PERMISSION_PLAYER),
    ("currentsong", PERMISSION_READ),
    ("decoders", PERMISSION_READ),
    ("delete", PERMISSION_PLAYER),
    ("deleteid", PERMISSION_PLAYER),
    ("delpartition", PERMISSION_ADMIN),
    ("disableoutput", PERMISSION_ADMIN),
    ("enableoutput", PERMISSION_ADMIN),
    ("find", PERMISSION_READ),
    ("findadd", PERMISSION_ADD),
    ("getfingerprint", PERMISSION_READ),
    ("getvol", PERMISSION_READ),
    ("idle", PERMISSION_READ),
    ("kill", PERMISSION_ADMIN),
    ("list", PERMISSION_READ),
    ("listall", PERMISSION_READ),
    ("listallinfo", PERMISSION_READ),
    ("listfiles", PERMISSION_READ),
    ("listmounts", PERMISSION_READ),
    ("listneighbors", PERMISSION_READ),
    ("listpartitions", PERMISSION_READ),
    ("listplaylist", PERMISSION_READ),
    ("listplaylistinfo", PERMISSION_READ),
    ("listplaylists", PERMISSION_READ),
    ("load", PERMISSION_ADD),
    ("lsinfo", PERMISSION_READ),
    ("mixrampdb", PERMISSION_PLAYER),
    ("mixrampdelay", PERMISSION_PLAYER),
    ("mount", PERMISSION_ADMIN),
    ("move", PERMISSION_PLAYER),
    ("moveid", PERMISSION_PLAYER),
    ("moveoutput", PERMISSION_ADMIN),
    ("newpartition", PERMISSION_ADMIN),
    ("next", PERMISSION_PLAYER),
    ("notcommands", PERMISSION_NONE),
    ("outputset", PERMISSION_ADMIN),
    ("outputs", PERMISSION_READ),
    ("partition", PERMISSION_READ),
    ("password", PERMISSION_NONE),
    ("pause", PERMISSION_PLAYER),
    ("ping", PERMISSION_NONE),
    ("play", PERMISSION_PLAYER),
    ("playid", PERMISSION_PLAYER),
    ("playlist", PERMISSION_READ),
    ("playlistadd", PERMISSION_CONTROL),
    ("playlistclear", PERMISSION_CONTROL),
    ("playlistdelete", PERMISSION_CONTROL),
    ("playlistfind", PERMISSION_READ),
    ("playlistid", PERMISSION_READ),
    ("playlistinfo", PERMISSION_READ),
    ("playlistlength", PERMISSION_READ),
    ("playlistmove", PERMISSION_CONTROL),
    ("playlistsearch", PERMISSION_READ),
    ("plchanges", PERMISSION_READ),
    ("plchangesposid", PERMISSION_READ),
    ("previous", PERMISSION_PLAYER),
    ("prio", PERMISSION_PLAYER),
    ("prioid", PERMISSION_PLAYER),
    ("protocol", PERMISSION_NONE),
    ("random", PERMISSION_PLAYER),
    ("rangeid", PERMISSION_ADD),
    ("readcomments", PERMISSION_READ),
    ("readmessages", PERMISSION_READ),
    ("readpicture", PERMISSION_READ),
    ("rename", PERMISSION_CONTROL),
    ("repeat", PERMISSION_PLAYER),
    ("replay_gain_mode", PERMISSION_PLAYER),
    ("replay_gain_status", PERMISSION_READ),
    ("rescan", PERMISSION_CONTROL),
    ("rm", PERMISSION_CONTROL),
    ("save", PERMISSION_CONTROL),
    ("search", PERMISSION_READ),
    ("searchadd", PERMISSION_ADD),
    ("searchaddpl", PERMISSION_CONTROL),
    ("searchcount", PERMISSION_READ),
    ("searchplaylist", PERMISSION_READ),
    ("seek", PERMISSION_PLAYER),
    ("seekcur", PERMISSION_PLAYER),
    ("seekid", PERMISSION_PLAYER),
    ("sendmessage", PERMISSION_CONTROL),
    ("setvol", PERMISSION_PLAYER),
    ("shuffle", PERMISSION_PLAYER),
    ("single", PERMISSION_PLAYER),
    ("stats", PERMISSION_READ),
    ("status", PERMISSION_READ),
    ("sticker", PERMISSION_ADMIN),
    ("stickernames", PERMISSION_ADMIN),
    ("stickernamestypes", PERMISSION_ADMIN),
    ("stickertypes", PERMISSION_ADMIN),
    ("stop", PERMISSION_PLAYER),
    ("stringnormalization", PERMISSION_NONE),
    ("subscribe", PERMISSION_READ),
    ("swap", PERMISSION_PLAYER),
    ("swapid", PERMISSION_PLAYER),
    ("tagtypes", PERMISSION_NONE),
    ("toggleoutput", PERMISSION_ADMIN),
    ("unmount", PERMISSION_ADMIN),
    ("unsubscribe", PERMISSION_READ),
    ("update", PERMISSION_CONTROL),
    ("urlhandlers", PERMISSION_READ),
    ("volume", PERMISSION_PLAYER),
];

/// `getfingerprint` is only dispatchable when the `fingerprint` feature is
/// compiled in; without it the handler always ACKs. Hide it from `commands`
/// so clients don't advertise a command this build can't run.
fn command_is_compiled_in(cmd: &str) -> bool {
    #[cfg(not(feature = "fingerprint"))]
    if cmd == "getfingerprint" {
        return false;
    }
    let _ = cmd;
    true
}

pub async fn handle_commands_command(conn_state: &ConnectionState) -> String {
    let mut resp = ResponseBuilder::new();
    for (cmd, perm) in COMMAND_PERMISSIONS {
        if conn_state.has_permission(*perm) && command_is_compiled_in(cmd) {
            resp.field("command", *cmd);
        }
    }
    resp.ok()
}

pub async fn handle_notcommands_command(conn_state: &ConnectionState) -> String {
    let mut resp = ResponseBuilder::new();
    for (cmd, perm) in COMMAND_PERMISSIONS {
        if !conn_state.has_permission(*perm) && command_is_compiled_in(cmd) {
            resp.field("command", *cmd);
        }
    }
    resp.ok()
}

/// Resolve every tag name (any case, like MPD's `tag_name_parse_i`) to its
/// canonical spelling, or return the ACK for the first unknown one. The whole
/// argument list is validated before any of it is applied.
fn canonical_tag_types(names: Vec<String>) -> Result<Vec<String>, String> {
    names
        .into_iter()
        .map(|name| {
            crate::connection::canonical_tag_type(&name)
                .map(str::to_string)
                .ok_or_else(|| {
                    ResponseBuilder::error(
                        crate::commands::utils::ACK_ERROR_ARG,
                        0,
                        "tagtypes",
                        &format!("Unknown tag type: {name}"),
                    )
                })
        })
        .collect()
}

pub async fn handle_tagtypes_command(
    conn_state: &mut ConnectionState,
    subcommand: Option<crate::parser::TagTypesSubcommand>,
) -> String {
    use crate::parser::TagTypesSubcommand;

    let mut resp = ResponseBuilder::new();

    // MPD's `global_tag_mask` defaults to All tags EXCEPT Comment
    // (tag/Settings.cxx: `TagMask::All() & ~TagMask(TAG_COMMENT)`), and is
    // ANDed into every client's effective mask (TagPrint.cxx). Only the
    // `metadata_to_use` config directive (unimplemented here) changes it, so
    // Comment never appears in `tagtypes` or `tagtypes available` output —
    // even after `tagtypes enable Comment`/`all` — though it stays a valid
    // tag name for filters and comment-reading commands.
    fn is_globally_advertised(tag: &str) -> bool {
        tag != "Comment"
    }

    match subcommand {
        None => {
            // List only the tags currently enabled for this connection,
            // masked by the server-wide default set.
            for tag in ALL_TAG_TYPES {
                if is_globally_advertised(tag) && conn_state.is_tag_enabled(tag) {
                    resp.field("tagtype", *tag);
                }
            }
        }
        Some(TagTypesSubcommand::Available) => {
            // List every tag type the server supports, regardless of this
            // connection's currently-enabled set (but still masked by the
            // server-wide default set).
            for tag in ALL_TAG_TYPES {
                if is_globally_advertised(tag) {
                    resp.field("tagtype", *tag);
                }
            }
        }
        Some(TagTypesSubcommand::All) => {
            // Enable all tag types for this client
            conn_state.enable_all_tags();
        }
        Some(TagTypesSubcommand::Clear) => {
            // Disable all tag types for this client
            conn_state.disable_all_tags();
        }
        Some(TagTypesSubcommand::Enable { tags }) => {
            // Enable specific tags for this client
            match canonical_tag_types(tags) {
                Ok(tags) => conn_state.enable_tags(tags),
                Err(e) => return e,
            }
        }
        Some(TagTypesSubcommand::Disable { tags }) => {
            // Disable specific tags for this client
            match canonical_tag_types(tags) {
                Ok(tags) => conn_state.disable_tags(tags),
                Err(e) => return e,
            }
        }
        Some(TagTypesSubcommand::Reset { tags }) => {
            // Reset specific tags to default state for this client
            match canonical_tag_types(tags) {
                Ok(tags) => conn_state.reset_tags(tags),
                Err(e) => return e,
            }
        }
    }

    resp.ok()
}

/// Known protocol features in MPD 0.24.x.
/// These are negotiable features that clients can enable/disable via the
/// `protocol` command.
const KNOWN_PROTOCOL_FEATURES: &[&str] = &["hide_playlists_in_root", "binary"];
pub async fn handle_protocol_command(
    conn_state: &mut ConnectionState,
    subcommand: Option<crate::parser::ProtocolSubcommand>,
) -> String {
    use crate::commands::utils::ACK_ERROR_ARG;
    use crate::parser::ProtocolSubcommand;
    let mut resp = ResponseBuilder::new();
    match subcommand {
        None => {
            // Bare `protocol` — list enabled features for this connection.
            // By default none are enabled, so this returns just OK.
            for feature in KNOWN_PROTOCOL_FEATURES {
                if conn_state.is_feature_enabled(feature) {
                    resp.field("feature", *feature);
                }
            }
        }
        Some(ProtocolSubcommand::Available) => {
            // List all known protocol features (regardless of enabled state)
            for feature in KNOWN_PROTOCOL_FEATURES {
                resp.field("feature", *feature);
            }
        }
        Some(ProtocolSubcommand::All) => {
            // Enable all known protocol features for this client
            conn_state.set_features(
                KNOWN_PROTOCOL_FEATURES
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            );
        }
        Some(ProtocolSubcommand::Clear) => {
            // Disable all protocol features for this client
            conn_state.clear_features();
        }
        Some(ProtocolSubcommand::Enable { features }) => {
            // Validate each feature name before enabling
            for feature in &features {
                if !KNOWN_PROTOCOL_FEATURES.contains(&feature.as_str()) {
                    return ResponseBuilder::error(
                        ACK_ERROR_ARG,
                        0,
                        "protocol",
                        "Unknown protocol feature",
                    );
                }
            }
            conn_state.enable_features(features);
        }
        Some(ProtocolSubcommand::Disable { features }) => {
            // Validate each feature name before disabling
            for feature in &features {
                if !KNOWN_PROTOCOL_FEATURES.contains(&feature.as_str()) {
                    return ResponseBuilder::error(
                        ACK_ERROR_ARG,
                        0,
                        "protocol",
                        "Unknown protocol feature",
                    );
                }
            }
            conn_state.disable_features(features);
        }
    }
    resp.ok()
}

/// The only string-normalization option MPD (and rmpd) currently support.
const KNOWN_STRING_NORMALIZATIONS: &[&str] = &["strip_diacritics"];

pub async fn handle_stringnormalization_command(
    conn_state: &mut ConnectionState,
    subcommand: Option<crate::parser::StringNormalizationSubcommand>,
) -> String {
    use crate::commands::utils::ACK_ERROR_ARG;
    use crate::parser::StringNormalizationSubcommand;
    let mut resp = ResponseBuilder::new();
    match subcommand {
        None => {
            // Bare `stringnormalization` — list enabled options for this
            // connection. None are enabled by default.
            for option in KNOWN_STRING_NORMALIZATIONS {
                if conn_state.is_normalization_enabled(option) {
                    resp.field("stringnormalization", *option);
                }
            }
        }
        Some(StringNormalizationSubcommand::Available) => {
            for option in KNOWN_STRING_NORMALIZATIONS {
                resp.field("stringnormalization", *option);
            }
        }
        Some(StringNormalizationSubcommand::All) => {
            conn_state.set_normalizations(
                KNOWN_STRING_NORMALIZATIONS
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            );
        }
        Some(StringNormalizationSubcommand::Clear) => {
            conn_state.clear_normalizations();
        }
        Some(StringNormalizationSubcommand::Enable { options }) => {
            for option in &options {
                if !KNOWN_STRING_NORMALIZATIONS.contains(&option.as_str()) {
                    return ResponseBuilder::error(
                        ACK_ERROR_ARG,
                        0,
                        "stringnormalization",
                        "Unknown string normalization",
                    );
                }
            }
            conn_state.enable_normalizations(options);
        }
        Some(StringNormalizationSubcommand::Disable { options }) => {
            for option in &options {
                if !KNOWN_STRING_NORMALIZATIONS.contains(&option.as_str()) {
                    return ResponseBuilder::error(
                        ACK_ERROR_ARG,
                        0,
                        "stringnormalization",
                        "Unknown string normalization",
                    );
                }
            }
            conn_state.disable_normalizations(options);
        }
    }
    resp.ok()
}

pub async fn handle_urlhandlers_command(conn_state: &ConnectionState) -> String {
    let mut resp = ResponseBuilder::new();

    // MPD only exposes the local `file://` handler to clients connected via
    // the local Unix socket (`Client::IsLocal`); remote clients never see it.
    if conn_state.is_local {
        resp.field("handler", "file://");
    }
    // Remote schemes come from the registered input plugins
    // (`rmpd_stream::url_handlers`), regardless of client locality.
    for handler in rmpd_stream::url_handlers() {
        resp.field("handler", &handler);
    }

    resp.ok()
}

pub async fn handle_decoders_command() -> String {
    let mut resp = ResponseBuilder::new();

    // Derived at runtime from every container/format reader Symphonia's probe has registered
    // (`playcore::format`), so this can never drift from what the scanner and
    // decoder actually accept. One `plugin:` block per registered reader, keyed by its
    // Symphonia `FormatInfo::short_name`.
    // Note: Unlike outputs, decoders are NOT separate entities - no blank lines between them
    for format in playcore::format::FORMAT_PLUGINS.iter() {
        resp.field("plugin", format.plugin);
        for suffix in &format.extensions {
            resp.field("suffix", suffix);
        }
        for mime in &format.mime_types {
            resp.field("mime_type", mime);
        }
    }

    resp.ok()
}
