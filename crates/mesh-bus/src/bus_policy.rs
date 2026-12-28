// SPDX-License-Identifier: Apache-2.0
//! D-Bus policy XML generator for `bt-bus` (backed by `busd`).

use std::fmt::Write;

/// Build a `busd`-compatible `<busconfig>` system-bus policy document.
///
/// Always permits UID `0` and `bus_uid`. Connect rules (`<allow user=.../>` and
/// `<allow group=.../>`) are placed in `<policy context="default">` per `busd`
/// policy semantics; `own` / `send` / `receive` rules live in matching user/group
/// policy blocks.
pub fn build_bus_policy_xml(
    bus_uid: u32,
    allow_users: &[String],
    allow_groups: &[String],
    bluez_users: &[String],
) -> String {
    let mut users = vec!["0".to_string(), bus_uid.to_string()];
    for user in allow_users {
        if !user.is_empty() && !users.iter().any(|u| u == user) {
            users.push(user.clone());
        }
    }

    let mut groups: Vec<String> = Vec::new();
    for group in allow_groups {
        if !group.is_empty() && !groups.iter().any(|g| g == group) {
            groups.push(group.clone());
        }
    }

    let mut xml = String::from(
        "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN\"\n\
         \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n\
         <busconfig>\n\
           <type>system</type>\n\
           <policy context=\"default\">\n\
             <deny own=\"*\"/>\n\
             <deny send_destination=\"*\"/>\n\
             <deny receive_sender=\"*\"/>\n",
    );

    for user in &users {
        let escaped = xml_escape(user);
        let _ = writeln!(xml, "    <allow user=\"{escaped}\"/>");
    }
    for group in &groups {
        let escaped = xml_escape(group);
        let _ = writeln!(xml, "    <allow group=\"{escaped}\"/>");
    }
    xml.push_str("  </policy>\n");

    let restrict_bluez_own = !bluez_users.is_empty();

    for user in &users {
        let escaped = xml_escape(user);
        let allow_own_all =
            !restrict_bluez_own || user == "0" || bluez_users.iter().any(|u| u == user);
        let _ = writeln!(xml, "  <policy user=\"{escaped}\">");
        if allow_own_all {
            xml.push_str("    <allow own=\"*\"/>\n");
        } else {
            xml.push_str("    <allow own_prefix=\"org.remote_unlock\"/>\n");
        }
        xml.push_str(
            "    <allow send_destination=\"*\"/>\n\
                 <allow receive_sender=\"*\"/>\n\
               </policy>\n",
        );
    }

    for group in &groups {
        let escaped = xml_escape(group);
        let _ = writeln!(xml, "  <policy group=\"{escaped}\">");
        if !restrict_bluez_own {
            xml.push_str("    <allow own=\"*\"/>\n");
        } else {
            xml.push_str("    <allow own_prefix=\"org.remote_unlock\"/>\n");
        }
        xml.push_str(
            "    <allow send_destination=\"*\"/>\n\
                 <allow receive_sender=\"*\"/>\n\
               </policy>\n",
        );
    }

    for user in bluez_users {
        if user.is_empty() || users.iter().any(|u| u == user) {
            continue;
        }
        let escaped = xml_escape(user);
        let _ = writeln!(
            xml,
            "  <policy user=\"{escaped}\">\n\
                 <allow own=\"org.bluez\"/>\n\
                 <allow send_destination=\"*\"/>\n\
                 <allow receive_sender=\"*\"/>\n\
               </policy>"
        );
    }

    xml.push_str("</busconfig>\n");
    xml
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use busd::config::{BusType, Config};
    use busd::policy::{Ids, Policy};

    #[test]
    fn generated_policy_parses_and_allows_group_and_root() {
        let xml = build_bus_policy_xml(1010, &[], &["audio".to_string()], &[]);
        let cfg = Config::parse(&xml).expect("valid busd XML");
        assert_eq!(cfg.r#type, Some(BusType::System));

        let ids = Ids::parse("root:x:0:0::/root:/bin/sh\n", "audio:x:17:\n");
        let policy = Policy::new(&cfg, &ids, 1010);

        assert!(policy.may_connect(0, &[0]));
        assert!(policy.may_connect(1010, &[1010]));
        assert!(policy.may_connect(1011, &[1011, 17]));
        assert!(!policy.may_connect(1008, &[1008]));
    }
}
