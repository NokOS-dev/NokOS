//! What one plugin gets: its configuration on stdin and the `CNI_*`
//! environment (spec 1.1, "Protocol" and "Execution of Network Configurations").

use serde_json::{Map, Value};

use super::config::{NetworkList, Plugin};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Add,
    Del,
    Check,
    Status,
    Version,
}

impl Command {
    pub fn name(self) -> &'static str {
        match self {
            Self::Add => "ADD",
            Self::Del => "DEL",
            Self::Check => "CHECK",
            Self::Status => "STATUS",
            Self::Version => "VERSION",
        }
    }
}

/// One interface of one container on one network, as the runtime names it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Attachment {
    pub container_id: String,
    /// Path of the network namespace; may be empty for DEL once it is gone.
    pub netns: String,
    pub ifname: String,
    /// `CNI_ARGS`, such as `K8S_POD_NAMESPACE`.
    pub args: Vec<(String, String)>,
    /// Values for the capabilities plugins ask for, such as `portMappings`.
    pub capability_args: Map<String, Value>,
}

/// The configuration of `plugin` with the fields the runtime adds: `name`
/// and `cniVersion` of the list, `prevResult`, and `runtimeConfig` with the
/// capability values the plugin asked for.
pub fn stdin(
    list: &NetworkList,
    plugin: &Plugin,
    prev: Option<&Value>,
    attachment: Option<&Attachment>,
) -> Vec<u8> {
    let mut config = plugin.raw.clone();
    config.insert("name".into(), Value::String(list.name.clone()));
    config.insert("cniVersion".into(), Value::String(list.cni_version.clone()));
    if let Some(prev) = prev {
        config.insert("prevResult".into(), prev.clone());
    }
    let runtime: Map<String, Value> = attachment
        .map(|a| {
            plugin
                .capabilities
                .iter()
                .filter_map(|cap| Some((cap.clone(), a.capability_args.get(cap)?.clone())))
                .collect()
        })
        .unwrap_or_default();
    if !runtime.is_empty() {
        config.insert("runtimeConfig".into(), Value::Object(runtime));
    }
    // A map of JSON values always serializes.
    serde_json::to_vec(&Value::Object(config)).unwrap_or_default()
}

/// The environment of a plugin. `path` is `CNI_PATH`. STATUS and VERSION
/// are not about one container, so they get only the command and the path.
pub fn env(command: Command, attachment: Option<&Attachment>, path: &str) -> Vec<(String, String)> {
    let mut env = vec![
        ("CNI_COMMAND".to_owned(), command.name().to_owned()),
        ("CNI_PATH".to_owned(), path.to_owned()),
    ];
    let per_container = matches!(command, Command::Add | Command::Del | Command::Check);
    if let (true, Some(a)) = (per_container, attachment) {
        env.push(("CNI_CONTAINERID".to_owned(), a.container_id.clone()));
        env.push(("CNI_NETNS".to_owned(), a.netns.clone()));
        env.push(("CNI_IFNAME".to_owned(), a.ifname.clone()));
        env.push(("CNI_ARGS".to_owned(), cni_args(&a.args)));
    }
    env
}

/// `K=V;K2=V2`. Pairs that would break the format are left out.
/// `IgnoreUnknown=1` comes first, as containerd sends it: plugins refuse
/// keys they do not know (such as `K8S_POD_NAME` for bridge) without it.
fn cni_args(args: &[(String, String)]) -> String {
    let pairs: Vec<String> = args
        .iter()
        .filter(|(k, v)| !k.is_empty() && !k.contains(['=', ';']) && !v.contains(';'))
        .filter(|(k, _)| k != "IgnoreUnknown")
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    if pairs.is_empty() {
        return String::new();
    }
    format!("IgnoreUnknown=1;{}", pairs.join(";"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::cni::config::parse_list;

    fn list() -> NetworkList {
        let text = r#"{"name":"cbr0","cniVersion":"1.0.0","plugins":[
            {"type":"bridge","bridge":"cni0","name":"ignored"},
            {"type":"portmap","capabilities":{"portMappings":true,"bandwidth":true}}]}"#;
        parse_list(text.as_bytes()).unwrap()
    }

    fn attachment() -> Attachment {
        let mut caps = Map::new();
        caps.insert(
            "portMappings".into(),
            json!([{"hostPort": 8080, "containerPort": 80}]),
        );
        caps.insert("ipRanges".into(), json!([]));
        Attachment {
            container_id: "abc".into(),
            netns: "/run/netns/abc".into(),
            ifname: "eth0".into(),
            args: vec![
                ("K8S_POD_NAMESPACE".into(), "default".into()),
                ("K8S_POD_NAME".into(), "web".into()),
                ("BAD;KEY".into(), "x".into()),
            ],
            capability_args: caps,
        }
    }

    #[test]
    fn first_plugin_gets_the_list_name_and_version() {
        let list = list();
        let a = attachment();
        let config: Value =
            serde_json::from_slice(&stdin(&list, &list.plugins[0], None, Some(&a))).unwrap();
        assert_eq!(config["name"], "cbr0");
        assert_eq!(config["cniVersion"], "1.0.0");
        assert_eq!(config["bridge"], "cni0");
        assert!(config.get("prevResult").is_none());
        assert!(
            config.get("runtimeConfig").is_none(),
            "asked for no capability"
        );
    }

    #[test]
    fn later_plugin_gets_prev_result_and_its_capabilities_only() {
        let list = list();
        let a = attachment();
        let prev = json!({"cniVersion": "1.0.0", "ips": []});
        let config: Value =
            serde_json::from_slice(&stdin(&list, &list.plugins[1], Some(&prev), Some(&a))).unwrap();
        assert_eq!(config["prevResult"], prev);
        assert_eq!(
            config["runtimeConfig"],
            json!({"portMappings": [{"hostPort": 8080, "containerPort": 80}]}),
            "bandwidth was asked for but not given; ipRanges was given but not asked for"
        );
    }

    #[test]
    fn environment_of_each_command() {
        let a = attachment();
        let add = env(Command::Add, Some(&a), "/opt/cni/bin:/usr/libexec/cni");
        let get = |key: &str| add.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("CNI_COMMAND"), Some("ADD"));
        assert_eq!(get("CNI_PATH"), Some("/opt/cni/bin:/usr/libexec/cni"));
        assert_eq!(get("CNI_CONTAINERID"), Some("abc"));
        assert_eq!(get("CNI_NETNS"), Some("/run/netns/abc"));
        assert_eq!(get("CNI_IFNAME"), Some("eth0"));
        assert_eq!(
            get("CNI_ARGS"),
            Some("IgnoreUnknown=1;K8S_POD_NAMESPACE=default;K8S_POD_NAME=web")
        );
        let status = env(Command::Status, Some(&a), "/p");
        assert_eq!(status.len(), 2);
        assert_eq!(status[0], ("CNI_COMMAND".to_owned(), "STATUS".to_owned()));
    }
}
