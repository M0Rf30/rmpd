// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! PipeWire output targeting and node naming shared by the PCM and DSD streams.

use pipewire::properties::PropertiesBox;
use rmpd_core::config::OutputConfig;

/// Node name advertised to the graph: the configured output name, or `"rmpd"`
/// when it is empty.
pub(crate) fn node_name_for(name: &str) -> String {
    if name.trim().is_empty() {
        "rmpd".to_owned()
    } else {
        name.to_owned()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PipeWireTarget {
    Id(u32),
    Name(String),
}

impl PipeWireTarget {
    /// PipeWire sink configured for the PCM stream by an `[[output]]` block.
    pub(crate) fn for_output(output: &OutputConfig) -> Option<Self> {
        Self::for_key(output, "target")
    }

    /// PipeWire sink for the native DSD stream: `dsd_target` when set, else
    /// `target`. Lets PCM go through a filter sink while DSD bypasses it.
    pub(crate) fn for_dsd_output(output: &OutputConfig) -> Option<Self> {
        Self::for_key(output, "dsd_target").or_else(|| Self::for_output(output))
    }

    fn for_key(output: &OutputConfig, key: &str) -> Option<Self> {
        output
            .setting_str(key)
            .and_then(|target| Self::parse(&target))
    }

    /// MPD treats a purely numeric `target` as a node id and anything else as
    /// an object name (`target.object`).
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.is_empty() {
            None
        } else {
            value.parse::<u32>().map_or_else(
                |_| Some(Self::Name(value.to_owned())),
                |id| Some(Self::Id(id)),
            )
        }
    }

    pub(crate) fn connect_id(&self) -> Option<u32> {
        match self {
            Self::Id(id) => Some(*id),
            Self::Name(_) => None,
        }
    }

    /// Point the stream at this target, and keep WirePlumber from replacing it
    /// with the target it remembers for the stream's key (`target.object`
    /// metadata overrides the client property). Streams without a configured
    /// target keep WirePlumber's default, so a sink picked in a mixer survives
    /// a reconnect.
    pub(crate) fn apply(&self, props: &mut PropertiesBox) {
        props.insert("state.restore-target", "false");
        if let Self::Name(name) = self {
            // `pw::keys::TARGET_OBJECT` needs the pipewire crate's v0_3_44
            // feature; rmpd-player enables only v0_3_33.
            props.insert("target.object", name.as_str());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_target_is_a_node_id() {
        assert_eq!(PipeWireTarget::parse(" 89 "), Some(PipeWireTarget::Id(89)));
    }

    #[test]
    fn non_numeric_target_is_a_node_name() {
        assert_eq!(
            PipeWireTarget::parse("alsa_output.usb-SABAJ"),
            Some(PipeWireTarget::Name("alsa_output.usb-SABAJ".into()))
        );
        assert_eq!(PipeWireTarget::parse("  "), None);
    }

    #[test]
    fn apply_sets_target_object_only_for_a_name() {
        let mut props = PropertiesBox::new();
        PipeWireTarget::Name("alsa_output.usb-SABAJ".into()).apply(&mut props);
        assert_eq!(props.get("target.object"), Some("alsa_output.usb-SABAJ"));

        let mut props = PropertiesBox::new();
        PipeWireTarget::Id(89).apply(&mut props);
        assert_eq!(props.get("target.object"), None);
    }

    #[test]
    fn connect_id_is_set_only_for_a_node_id() {
        assert_eq!(PipeWireTarget::Id(89).connect_id(), Some(89));
        assert_eq!(
            PipeWireTarget::Name("alsa_output.usb-SABAJ".into()).connect_id(),
            None
        );
    }

    #[test]
    fn output_target_and_node_name_normalize_configured_values() {
        let mut cfg = OutputConfig::cpal_default();
        assert_eq!(node_name_for(&cfg.name), "Default Output");
        assert_eq!(PipeWireTarget::for_output(&cfg), None);

        cfg.settings
            .insert("target".to_owned(), toml::Value::String(" 42 ".to_owned()));
        assert_eq!(
            PipeWireTarget::for_output(&cfg),
            Some(PipeWireTarget::Id(42))
        );

        cfg.name = "  ".to_owned();
        assert_eq!(node_name_for(&cfg.name), "rmpd");
    }

    #[test]
    fn dsd_target_overrides_target_for_native_dsd() {
        let mut cfg = OutputConfig::cpal_default();
        cfg.settings
            .insert("target".to_owned(), toml::Value::String("ee_sink".into()));
        assert_eq!(
            PipeWireTarget::for_dsd_output(&cfg),
            Some(PipeWireTarget::Name("ee_sink".into())),
            "without dsd_target, DSD uses target"
        );

        cfg.settings.insert(
            "dsd_target".to_owned(),
            toml::Value::String("alsa_output.usb-SABAJ".into()),
        );
        assert_eq!(
            PipeWireTarget::for_output(&cfg),
            Some(PipeWireTarget::Name("ee_sink".into()))
        );
        assert_eq!(
            PipeWireTarget::for_dsd_output(&cfg),
            Some(PipeWireTarget::Name("alsa_output.usb-SABAJ".into()))
        );
    }

    #[test]
    fn a_configured_target_is_not_replaced_by_a_remembered_one() {
        for target in [PipeWireTarget::Id(89), PipeWireTarget::Name("dac".into())] {
            let mut props = PropertiesBox::new();
            target.apply(&mut props);
            assert_eq!(props.get("state.restore-target"), Some("false"));
        }
    }
}
