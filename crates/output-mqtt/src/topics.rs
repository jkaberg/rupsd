//! Pure topic builder.

/// A node or UPS name that does not fit `[a-z0-9_-]`, 1-32.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid name {0:?}: want [a-z0-9_-], 1-32 chars")]
pub struct NameError(pub String);

fn valid(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

/// Topics of one node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topics {
    node: String,
}

/// Topics of one UPS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceTopics {
    pub availability: String,
    pub state: String,
    pub meta: String,
    pub event: String,
    /// Inbound command requests (subscribed only when commands are on).
    pub cmd: String,
    /// Where the outcome of a command is published (not retained).
    pub result: String,
}

impl DeviceTopics {
    /// Inbound topic of Home Assistant's button for `command`.
    pub fn press(&self, command: &str) -> String {
        format!("{}/press/{command}", self.cmd.trim_end_matches("/cmd"))
    }
}

/// What an inbound command topic names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandTopic {
    /// `rupsd/<node>/<device>/cmd`: a JSON request.
    Cmd { device: String },
    /// `rupsd/<node>/<device>/press/<command>`: a button press.
    Press { device: String, command: String },
}

impl Topics {
    /// Subscription filter of the JSON command topics.
    pub fn cmd_filter(&self) -> String {
        format!("rupsd/{}/+/cmd", self.node)
    }

    /// Subscription filter of the button press topics.
    pub fn press_filter(&self) -> String {
        format!("rupsd/{}/+/press/+", self.node)
    }

    /// Classify an inbound topic; `None` for anything else.
    pub fn parse_command(&self, topic: &str) -> Option<CommandTopic> {
        let rest = topic.strip_prefix(&format!("rupsd/{}/", self.node))?;
        let parts: Vec<&str> = rest.split('/').collect();
        match parts.as_slice() {
            [dev, "cmd"] if valid(dev) => Some(CommandTopic::Cmd {
                device: (*dev).to_owned(),
            }),
            [dev, "press", cmd] if valid(dev) && !cmd.is_empty() => Some(CommandTopic::Press {
                device: (*dev).to_owned(),
                command: (*cmd).to_owned(),
            }),
            _ => None,
        }
    }
}

impl Topics {
    pub fn new(node: &str) -> Result<Topics, NameError> {
        if valid(node) {
            Ok(Topics { node: node.into() })
        } else {
            Err(NameError(node.into()))
        }
    }

    pub fn node(&self) -> &str {
        &self.node
    }

    /// `rupsd/<node>/availability`, also the last-will topic.
    pub fn availability(&self) -> String {
        format!("rupsd/{}/availability", self.node)
    }

    pub fn policy(&self) -> String {
        format!("rupsd/{}/policy", self.node)
    }

    /// Host-scope events.
    pub fn event(&self) -> String {
        format!("rupsd/{}/event", self.node)
    }

    pub fn device(&self, ups: &str) -> Result<DeviceTopics, NameError> {
        if !valid(ups) {
            return Err(NameError(ups.into()));
        }
        let base = format!("rupsd/{}/{}", self.node, ups);
        Ok(DeviceTopics {
            availability: format!("{base}/availability"),
            state: format!("{base}/state"),
            meta: format!("{base}/meta"),
            event: format!("{base}/event"),
            cmd: format!("{base}/cmd"),
            result: format!("{base}/result"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_topics() {
        let t = Topics::new("rack1").unwrap();
        assert_eq!(t.availability(), "rupsd/rack1/availability");
        assert_eq!(t.policy(), "rupsd/rack1/policy");
        assert_eq!(t.event(), "rupsd/rack1/event");
    }

    #[test]
    fn device_topics() {
        let d = Topics::new("rack1").unwrap().device("server").unwrap();
        assert_eq!(d.availability, "rupsd/rack1/server/availability");
        assert_eq!(d.state, "rupsd/rack1/server/state");
        assert_eq!(d.meta, "rupsd/rack1/server/meta");
        assert_eq!(d.event, "rupsd/rack1/server/event");
    }

    #[test]
    fn command_topics_are_built_and_parsed() {
        let t = Topics::new("rack1").unwrap();
        let d = t.device("server").unwrap();
        assert_eq!(d.cmd, "rupsd/rack1/server/cmd");
        assert_eq!(d.result, "rupsd/rack1/server/result");
        assert_eq!(
            d.press("beeper.mute"),
            "rupsd/rack1/server/press/beeper.mute"
        );
        assert_eq!(t.cmd_filter(), "rupsd/rack1/+/cmd");
        assert_eq!(t.press_filter(), "rupsd/rack1/+/press/+");
        assert_eq!(
            t.parse_command("rupsd/rack1/server/cmd"),
            Some(CommandTopic::Cmd {
                device: "server".into()
            })
        );
        assert_eq!(
            t.parse_command("rupsd/rack1/server/press/beeper.mute"),
            Some(CommandTopic::Press {
                device: "server".into(),
                command: "beeper.mute".into()
            })
        );
        for other in [
            "rupsd/rack1/cmd",
            "rupsd/rack1/server/state",
            "rupsd/rack1/server/press",
            "rupsd/rack1/server/press/a/b",
            "rupsd/other/server/cmd",
            "rupsd/rack1/Bad/cmd",
        ] {
            assert_eq!(t.parse_command(other), None, "{other}");
        }
    }

    #[test]
    fn names_are_validated() {
        let long = "a".repeat(33);
        for bad in ["", "Rack", "a/b", "a b", "a#", "a+", "é", long.as_str()] {
            assert!(Topics::new(bad).is_err(), "{bad:?}");
            assert!(Topics::new("n").unwrap().device(bad).is_err(), "{bad:?}");
        }
        for ok in ["a", "rack-1_x", &"a".repeat(32)] {
            assert!(Topics::new(ok).is_ok());
        }
    }
}
