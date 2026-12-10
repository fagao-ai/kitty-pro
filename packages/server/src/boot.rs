//! The optional headless boot: connect from the saved profile, then point the
//! operating system's proxy at the core.
//!
//! This is deliberately not the desktop app's login restore. A desktop app owns a
//! window and can wait for a TUN authorization dialog; a web server launched by a
//! service manager cannot. `--system-proxy` therefore refuses a profile with TUN
//! enabled rather than starting a core whose visible switch and actual mode
//! disagree. Otherwise it starts the core in mixed proxy mode and enables the OS
//! proxy only after the core reports running. A failure leaves the HTTP control
//! surface up so the user can open the page and fix the profile.

use proxy_core::{AppProfile, ConnectionRequest, ProxyNode, Subscription};

pub(crate) async fn connect_and_enable_system_proxy() -> Result<(), String> {
    let status = api::core_status()
        .await
        .map_err(|error| error.to_string())?;
    if status.state != "running" {
        let mut profile = api::load_profile()
            .await
            .map_err(|error| error.to_string())?;
        proxy_core::migrate_app_profile(&mut profile);
        let request = startup_request(&profile)?;
        let started = api::set_core_enabled(true, Some(request))
            .await
            .map_err(|error| error.to_string())?;
        if started.state != "running" {
            return Err(started
                .note
                .unwrap_or_else(|| format!("内核未进入运行状态（当前：{}）", started.state)));
        }
    }
    api::set_system_proxy(true)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// The startup request, or the reason this profile cannot be started unattended.
fn startup_request(profile: &AppProfile) -> Result<ConnectionRequest, String> {
    if profile.tun_enabled {
        return Err(
            "配置启用了 TUN；无人值守启动无法处理授权弹窗，请先在页面关闭 TUN 或手动启动".into(),
        );
    }
    let request = connection_request(profile);
    if request.nodes.is_empty() {
        return Err("本地配置没有可用节点，无法启动内核".into());
    }
    Ok(request)
}

/// Build the same request the page would build when it presses 启动代理.
///
/// Kept beside the boot path rather than in the HTTP layer: this is the only
/// server-side place that turns a stored profile into a connection. `tun` stays
/// off for the reason the module comment gives; `easy_tier` is disabled because
/// the overlay is a mobile feature in this app, and process rules are available
/// on every platform this binary runs on.
fn connection_request(profile: &AppProfile) -> ConnectionRequest {
    let active = resolve_active_subscription_id(profile);
    let nodes = subscription_nodes(&profile.subscriptions, active);
    let selected_tag = select_available_tag(&nodes, &profile.selected_tag);
    let mut group_selections = profile.group_selections.clone();
    if selected_tag.is_empty() {
        group_selections.remove("proxy");
    } else {
        group_selections.insert("proxy".to_owned(), selected_tag.clone());
    }
    let script_applied = profile.config_script_enabled && !profile.config_script.trim().is_empty();
    let mut easy_tier = profile.easy_tier.clone();
    easy_tier.enabled = false;

    ConnectionRequest {
        nodes,
        selected_tag,
        proxy_server_nameservers: active_subscription_nameservers(&profile.subscriptions, active),
        mode: profile.tunnel_mode,
        tun: false,
        allow_lan: profile.allow_lan,
        custom_rules: if script_applied {
            Vec::new()
        } else {
            profile.custom_rules.clone()
        },
        dns_overrides: profile.dns_overrides.clone(),
        config_script: script_applied.then(|| profile.config_script.clone()),
        group_selections,
        easy_tier,
    }
}

/// The active subscription, repaired the way the interface repairs it on load:
/// a stale id falls back to the subscription that owns the selected node, then to
/// the first one.
fn resolve_active_subscription_id(profile: &AppProfile) -> Option<u64> {
    profile
        .active_subscription_id
        .filter(|id| {
            profile
                .subscriptions
                .iter()
                .any(|subscription| subscription.id == *id)
        })
        .or_else(|| {
            profile
                .subscriptions
                .iter()
                .find(|subscription| {
                    subscription
                        .nodes
                        .iter()
                        .any(|node| node.tag == profile.selected_tag)
                })
                .map(|subscription| subscription.id)
        })
        .or_else(|| {
            profile
                .subscriptions
                .first()
                .map(|subscription| subscription.id)
        })
}

fn subscription_nodes(
    subscriptions: &[Subscription],
    subscription_id: Option<u64>,
) -> Vec<ProxyNode> {
    subscription_id
        .and_then(|id| {
            subscriptions
                .iter()
                .find(|subscription| subscription.id == id)
        })
        .map(|subscription| subscription.nodes.clone())
        .unwrap_or_default()
}

fn active_subscription_nameservers(
    subscriptions: &[Subscription],
    active: Option<u64>,
) -> Vec<String> {
    subscriptions
        .iter()
        .find(|subscription| Some(subscription.id) == active)
        .map(|subscription| subscription.proxy_server_nameservers.clone())
        .unwrap_or_default()
}

fn select_available_tag(nodes: &[ProxyNode], requested: &str) -> String {
    if nodes.iter().any(|node| node.tag == requested) {
        requested.to_owned()
    } else {
        nodes
            .first()
            .map(|node| node.tag.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_core::{CustomRule, EasyTierSettings, Subscription, TunnelMode};

    fn node(tag: &str) -> ProxyNode {
        ProxyNode {
            tag: tag.to_owned(),
            name: tag.to_owned(),
            protocol: proxy_core::ProxyProtocol::Socks5,
            server: "127.0.0.1".to_owned(),
            port: 1080,
            auth: proxy_core::ProxyAuth::None,
            transport: proxy_core::TransportOptions::default(),
            tls: proxy_core::TlsOptions::default(),
            hysteria2: None,
        }
    }

    fn subscription(id: u64, tags: &[&str]) -> Subscription {
        Subscription {
            id,
            name: format!("subscription-{id}"),
            source: format!("https://example.com/subscription-{id}"),
            nodes: tags.iter().map(|tag| node(tag)).collect(),
            proxy_server_nameservers: vec![format!("https://dns-{id}.example/dns-query")],
            rejected_count: 0,
        }
    }

    #[test]
    fn the_boot_request_repairs_the_active_subscription_and_selection() {
        let profile = AppProfile {
            subscriptions: vec![
                subscription(1, &["subscription-1-A"]),
                subscription(2, &["subscription-2-B"]),
            ],
            active_subscription_id: Some(99),
            selected_tag: "subscription-2-gone".to_owned(),
            ..AppProfile::default()
        };

        let request = connection_request(&profile);
        assert_eq!(request.selected_tag, "subscription-1-A");
        assert_eq!(
            request
                .nodes
                .iter()
                .map(|node| node.tag.as_str())
                .collect::<Vec<_>>(),
            vec!["subscription-1-A"]
        );
        assert_eq!(
            request.group_selections.get("proxy").map(String::as_str),
            Some("subscription-1-A")
        );
        assert_eq!(
            request.proxy_server_nameservers,
            vec!["https://dns-1.example/dns-query"]
        );
    }

    #[test]
    fn the_boot_request_prefers_the_subscription_that_owns_the_selected_node() {
        let profile = AppProfile {
            subscriptions: vec![
                subscription(1, &["subscription-1-A"]),
                subscription(2, &["subscription-2-B"]),
            ],
            active_subscription_id: None,
            selected_tag: "subscription-2-B".to_owned(),
            ..AppProfile::default()
        };

        let request = connection_request(&profile);
        assert_eq!(request.selected_tag, "subscription-2-B");
        assert_eq!(request.nodes[0].tag, "subscription-2-B");
    }

    #[test]
    fn the_boot_request_is_proxy_only_and_the_script_owns_the_rules() {
        let easy_tier = EasyTierSettings {
            enabled: true,
            ..EasyTierSettings::default()
        };
        let profile = AppProfile {
            subscriptions: vec![subscription(1, &["node-A"])],
            selected_tag: "node-A".to_owned(),
            tunnel_mode: TunnelMode::Global,
            tun_enabled: true,
            allow_lan: true,
            custom_rules: vec![CustomRule {
                id: 1,
                enabled: true,
                match_type: proxy_core::CustomRuleMatch::DomainSuffix,
                value: "example.com".to_owned(),
                action: proxy_core::CustomRuleAction::Direct,
            }],
            config_script_enabled: true,
            config_script: "({ main: () => ({}) })".to_owned(),
            easy_tier,
            ..AppProfile::default()
        };

        let request = connection_request(&profile);
        assert!(
            !request.tun,
            "a headless web boot cannot answer a TUN prompt"
        );
        assert!(request.allow_lan);
        assert_eq!(request.mode, TunnelMode::Global);
        assert!(request.custom_rules.is_empty());
        assert!(request.config_script.is_some());
        assert!(!request.easy_tier.enabled);
    }

    #[test]
    fn an_empty_profile_produces_no_nodes_and_clears_the_proxy_choice() {
        let request = connection_request(&AppProfile::default());
        assert!(request.nodes.is_empty());
        assert!(request.selected_tag.is_empty());
        assert!(!request.group_selections.contains_key("proxy"));
    }

    #[test]
    fn unattended_start_refuses_tun_and_an_empty_profile() {
        assert!(startup_request(&AppProfile::default())
            .unwrap_err()
            .contains("没有可用节点"));
        let profile = AppProfile {
            subscriptions: vec![subscription(1, &["node-A"])],
            selected_tag: "node-A".to_owned(),
            tun_enabled: true,
            ..AppProfile::default()
        };
        assert!(startup_request(&profile).unwrap_err().contains("TUN"));
    }
}
