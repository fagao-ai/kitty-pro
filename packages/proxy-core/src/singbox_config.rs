use crate::{
    dns_override_match_supported, dns_override_matches, normalize_custom_rule_value,
    ConnectionRequest, CustomRule, CustomRuleAction, CustomRuleMatch, DnsOverride,
    EasyTierSettings, ProxyAuth, ProxyGroup, ProxyGroupKind, ProxyNode, ProxyProtocol, TunnelMode,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use url::Url;

pub const CHINA_GEOSITE_RULE_SET_URL: &str =
    "https://cdn.jsdelivr.net/gh/MetaCubeX/meta-rules-dat@sing/geo/geosite/cn.srs";
pub const CHINA_GEOIP_RULE_SET_URL: &str =
    "https://cdn.jsdelivr.net/gh/MetaCubeX/meta-rules-dat@sing/geo/geoip/cn.srs";
const SECURE_DNS_SERVER: &str = "1.1.1.1";
const SECURE_DNS_SERVER_NAME: &str = "cloudflare-dns.com";
const PROXY_ENDPOINT_DNS_SERVER: &str = "1.12.12.12";
const PROXY_ENDPOINT_DNS_SERVER_NAME: &str = "doh.pub";
pub const EASY_TIER_OUTBOUND: &str = "easyTier";
const EASY_TIER_DNS_ZONE: &str = "et.net";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleSetCachePaths {
    pub geosite: String,
    pub geoip: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SingBoxOptions {
    pub mixed_port: u16,
    pub listen: String,
    pub log_level: String,
    /// Optional loopback-only endpoint used internally to read traffic counters.
    pub traffic_api_port: Option<u16>,
    /// Per-process authentication for the internal traffic endpoint.
    pub traffic_api_secret: Option<String>,
    /// Validated local rule-set files. Local rule sets are watched by
    /// sing-box and reloaded when the updater atomically replaces them.
    pub rule_set_cache: Option<RuleSetCachePaths>,
    /// Persistent sing-box cache used for remote rule sets and, in TUN mode,
    /// stable FakeIP-to-domain mappings across core restarts.
    pub cache_file: Option<String>,
}

impl Default for SingBoxOptions {
    fn default() -> Self {
        Self {
            mixed_port: 7890,
            listen: "127.0.0.1".to_string(),
            log_level: "info".to_string(),
            traffic_api_port: None,
            traffic_api_secret: None,
            rule_set_cache: None,
            cache_file: None,
        }
    }
}

pub fn build_singbox_config(request: &ConnectionRequest, options: &SingBoxOptions) -> Value {
    let mut inbounds = vec![json!({
        "type": "mixed",
        "tag": "mixed-in",
        "listen": options.listen,
        "listen_port": options.mixed_port,
    })];
    if request.tun {
        let mut tun_inbound = json!({
            "type": "tun",
            "tag": "tun-in",
            // Keep both address families captured. FakeIP below restores the
            // original domain before dialing, so an IPv4-only upstream does
            // not receive a browser-selected IPv6 literal.
            "address": ["172.19.0.1/30", "fdfe:dcba:9876::1/126"],
            "auto_route": true,
            "strict_route": true,
            "stack": "system",
            // Without an explicit MTU the system stack inherits the utun
            // maximum (65535), so clients negotiate huge TCP segments and
            // throughput collapses to ~1 Mbps through the userspace forwarder
            // (WeChat image uploads crawl while small text packets are fine).
            // Match the physical link so MSS negotiation stays normal.
            "mtu": 1500,
        });
        let route_exclusions = proxy_endpoint_routes(request);
        if !route_exclusions.is_empty() {
            tun_inbound["route_exclude_address"] = json!(route_exclusions);
        }
        inbounds.push(tun_inbound);
    }

    let mut outbounds: Vec<Value> = request
        .nodes
        .iter()
        .map(|node| {
            node_to_outbound(
                node,
                &request.dns_overrides,
                request.easy_tier.is_active().then_some(&request.easy_tier),
            )
        })
        .collect();
    if request.easy_tier.is_active() {
        outbounds.push(easy_tier_outbound(&request.easy_tier));
    }
    let node_tags: Vec<&str> = request.nodes.iter().map(|node| node.tag.as_str()).collect();
    let selected = if request
        .nodes
        .iter()
        .any(|node| node.tag == request.selected_tag)
    {
        request.selected_tag.as_str()
    } else {
        node_tags.first().copied().unwrap_or("direct")
    };
    outbounds.push(json!({
        "type": "selector",
        "tag": "proxy",
        "outbounds": node_tags,
        "default": selected,
    }));
    outbounds.push(json!({ "type": "direct", "tag": "direct" }));
    outbounds.push(json!({ "type": "block", "tag": "block" }));

    let route_final = match request.mode {
        TunnelMode::Direct => "direct",
        TunnelMode::Rule | TunnelMode::Global => "proxy",
    };
    let mut rules = vec![json!({ "port": 53, "action": "hijack-dns" })];
    let easy_tier_active = request.easy_tier.is_active();
    if easy_tier_active {
        // MagicDNS names only exist inside the overlay. The DNS rules reject
        // or fakeip the zone so the client connects by domain and this rule
        // delivers it to the outbound, which resolves the hostname from the
        // peer list. It must stay ahead of the overrides and every direct
        // rule: a profile carried over from a desktop setup can contain a
        // direct rule (or a resolve override pointing at a machine-local
        // resolver) for the zone, and either would steal the traffic.
        rules.push(json!({
            "domain_suffix": [EASY_TIER_DNS_ZONE],
            "action": "route",
            "outbound": EASY_TIER_OUTBOUND,
        }));
        // Bare hostnames ("hezz-m6") are the overlay's short form of
        // MagicDNS. Android has no search domains, so the short name is all
        // the client ever sends. The outbound resolves it against the peer
        // list and falls back to a direct dial for LAN short names, so an
        // intranet host is not swallowed by the overlay.
        rules.push(json!({
            "domain_regex": ["^[^.]+$"],
            "action": "route",
            "outbound": EASY_TIER_OUTBOUND,
        }));
    }
    for (index, rule) in numbered_dns_overrides(&request.dns_overrides) {
        // The field is the kind's own — `domain`, `domain_suffix` or `domain_keyword` — so the
        // rule means on the road what the screen said it means. Hardcoding `domain_suffix` here
        // would quietly narrow an exact-domain rule to a suffix one: `example.com` would then also
        // cover `a.example.com`, which is a different promise and an unasked-for one.
        let field = rule.match_type.singbox_field();
        // `resolve` pre-resolves matching hosts with the dedicated server and
        // leaves matching to continue. Once DestinationAddresses is populated,
        // the eventual dial skips `default_domain_resolver` entirely.
        rules.push(json!({
            (field): [rule.domain_suffix.clone()],
            "action": "resolve",
            "server": format!("dns-override-{index}"),
        }));
        rules.push(json!({
            (field): [rule.domain_suffix.clone()],
            "action": "route",
            "outbound": "direct",
        }));
    }
    if easy_tier_active {
        // Sniff before the overlay rule: a MagicDNS destination is a domain
        // until the protocol header is read, and a domain rule cannot match
        // before that. The CIDR and the zone are separate rules because
        // sing-box combines fields in one rule with AND.
        rules.push(json!({ "action": "sniff" }));
        let routes = request.easy_tier.route_cidrs();
        if !routes.is_empty() {
            rules.push(json!({
                "ip_cidr": routes,
                "action": "route",
                "outbound": EASY_TIER_OUTBOUND,
            }));
        }
    }
    if request.mode == TunnelMode::Rule {
        if !easy_tier_active {
            rules.push(json!({ "action": "sniff" }));
        }
        rules.push(json!({ "ip_is_private": true, "action": "route", "outbound": "direct" }));
        rules.extend(
            request
                .custom_rules
                .iter()
                .filter(|rule| rule.enabled)
                .filter_map(custom_rule_to_value),
        );
        rules.push(json!({ "rule_set": "geosite-cn", "action": "route", "outbound": "direct" }));
        rules.push(json!({ "rule_set": "geoip-cn", "action": "route", "outbound": "direct" }));
    }
    let rule_sets = match (request.mode, options.rule_set_cache.as_ref()) {
        (TunnelMode::Rule, Some(paths)) => vec![
            json!({
                "type": "local",
                "tag": "geosite-cn",
                "format": "binary",
                "path": paths.geosite,
            }),
            json!({
                "type": "local",
                "tag": "geoip-cn",
                "format": "binary",
                "path": paths.geoip,
            }),
        ],
        (TunnelMode::Rule, None) => vec![
            json!({
                "type": "remote",
                "tag": "geosite-cn",
                "format": "binary",
                "url": CHINA_GEOSITE_RULE_SET_URL,
                "download_detour": "direct",
                "update_interval": "168h",
            }),
            json!({
                "type": "remote",
                "tag": "geoip-cn",
                "format": "binary",
                "url": CHINA_GEOIP_RULE_SET_URL,
                "download_detour": "direct",
                "update_interval": "168h",
            }),
        ],
        (TunnelMode::Global | TunnelMode::Direct, _) => Vec::new(),
    };
    let (dns, subscription_dns) = build_dns_config(request);
    // Never hand default outbound resolution to the `local` DNS transport:
    // macOS's resolver can return the system proxy for a hostname, sending
    // that DNS request back through the same mixed listener and failing the
    // direct dial. The encrypted bootstrap server bypasses the mixed
    // listener by IP and is safe in every mode.
    let default_domain_resolver = if request.mode == TunnelMode::Direct {
        "dns-bootstrap"
    } else if subscription_dns {
        "dns-subscription"
    } else {
        "dns-bootstrap"
    };

    let mut config = json!({
        "log": {
            "level": options.log_level,
            "timestamp": true,
        },
        "dns": dns,
        "inbounds": inbounds,
        "outbounds": outbounds,
        "route": {
            // Mixed/system-proxy connections must follow host routes so
            // tailnets and other VPN interfaces remain reachable. Desktop
            // TUN mode still pins outbounds to avoid re-entering its own TUN.
            "auto_detect_interface": request.tun,
            // Proxy endpoints and rule-set downloads must resolve through a
            // direct encrypted resolver without trusting the system DNS.
            "default_domain_resolver": default_domain_resolver,
            "rules": rules,
            "rule_set": rule_sets,
            "final": route_final,
        },
    });
    let mut experimental = Map::new();
    if let Some(path) = options.cache_file.as_deref() {
        experimental.insert(
            "cache_file".to_string(),
            json!({
                "enabled": true,
                "path": path,
                "store_fakeip": request.tun && request.mode != TunnelMode::Direct,
            }),
        );
    }
    if let Some(port) = options.traffic_api_port {
        experimental.insert(
            "clash_api".to_string(),
            json!({
                "external_controller": format!("127.0.0.1:{port}"),
                "secret": options.traffic_api_secret,
            }),
        );
    }
    if !experimental.is_empty() {
        config["experimental"] = Value::Object(experimental);
    }
    config
}

fn build_dns_config(request: &ConnectionRequest) -> (Value, bool) {
    let mut servers = vec![json!({
        "type": "local",
        "tag": "dns-direct",
    })];
    let mut rules = Vec::new();
    let easy_tier_active = request.easy_tier.is_active();
    if easy_tier_active && request.mode == TunnelMode::Direct {
        // No public resolver knows the overlay zone; fail fast instead of
        // letting every MagicDNS lookup wait out an upstream timeout.
        rules.push(json!({
            "domain_suffix": [EASY_TIER_DNS_ZONE],
            "action": "reject",
        }));
    }
    for (index, rule) in numbered_dns_overrides(&request.dns_overrides) {
        let tag = format!("dns-override-{index}");
        servers.push(dns_override_server(rule, &tag));
        rules.push(json!({
            (rule.match_type.singbox_field()): [rule.domain_suffix.clone()],
            "action": "route",
            "server": tag,
        }));
    }
    if request.mode == TunnelMode::Direct {
        // The default outbound may still need a hostname resolved, and it
        // must not do so through the `local` transport that started the
        // system-proxy loop. Always provide the IP-addressed bootstrap server,
        // even though direct-mode final DNS remains `local` for routed
        // queries.
        servers.push(json!({
            "type": "https",
            "tag": "dns-bootstrap",
            "server": PROXY_ENDPOINT_DNS_SERVER,
            "server_port": 443,
            "path": "/dns-query",
            "tls": {
                "enabled": true,
                "server_name": PROXY_ENDPOINT_DNS_SERVER_NAME,
            },
        }));
        let mut dns = json!({
            "servers": servers,
            "final": "dns-direct",
        });
        if !rules.is_empty() {
            dns["rules"] = json!(rules);
        }
        return (dns, false);
    }

    servers.push(json!({
        "type": "https",
        "tag": "dns-bootstrap",
        "server": PROXY_ENDPOINT_DNS_SERVER,
        "server_port": 443,
        "path": "/dns-query",
        "tls": {
            "enabled": true,
            "server_name": PROXY_ENDPOINT_DNS_SERVER_NAME,
        },
    }));
    let subscription_dns = request
        .proxy_server_nameservers
        .iter()
        .find_map(|server| subscription_https_dns_server(server));
    let has_subscription_dns = subscription_dns.is_some();
    if let Some(server) = subscription_dns {
        servers.push(server);
    }
    servers.push(json!({
        "type": "https",
        "tag": "dns-proxy",
        "server": SECURE_DNS_SERVER,
        "server_port": 443,
        "path": "/dns-query",
        "tls": {
            "enabled": true,
            "server_name": SECURE_DNS_SERVER_NAME,
        },
        "detour": "proxy",
    }));

    rules.extend([
        json!({
            "query_type": ["PTR"],
            "action": "route",
            "server": "dns-direct",
        }),
        json!({
            "domain_suffix": ["lan", "local", "home.arpa"],
            "action": "route",
            "server": "dns-direct",
        }),
    ]);
    if request.mode == TunnelMode::Rule {
        rules.extend(
            request
                .custom_rules
                .iter()
                .filter(|rule| rule.enabled && rule.action == CustomRuleAction::Direct)
                .filter_map(custom_direct_dns_rule_to_value),
        );
        // Chinese/domestic domains are answered only with IPv4. WeChat and
        // other Tencent apps prefer IPv6 for media uploads; if the host has
        // no real IPv6 connectivity the direct IPv6 dial fails (image send
        // breaks) while IPv4 text traffic keeps working.
        rules.push(json!({
            "rule_set": "geosite-cn",
            "action": "route",
            "server": "dns-direct",
            "strategy": "ipv4_only",
        }));
    }

    let use_fakeip = request.tun;
    if use_fakeip {
        servers.push(json!({
            "type": "fakeip",
            "tag": "dns-fakeip",
            "inet4_range": "198.18.0.0/15",
            "inet6_range": "fc00::/18",
        }));
        if easy_tier_active {
            // The zone rule goes first, ahead of user overrides: a profile
            // synced from a desktop can point et.net at a resolver (e.g. a
            // Tailscale address) that only exists on that machine. Inside
            // the tunnel the EasyTier outbound owns the zone and resolves
            // it from the peer list, so the query must land on fakeip and
            // the connection must travel by domain. IPv4 only: the overlay
            // has no IPv6 addressing.
            rules.insert(
                0,
                json!({
                    "domain_suffix": [EASY_TIER_DNS_ZONE],
                    "action": "route",
                    "server": "dns-fakeip",
                    "strategy": "ipv4_only",
                }),
            );
        }
        rules.push(json!({
            "query_type": ["A", "AAAA"],
            "action": "route",
            "server": "dns-fakeip",
        }));
    } else if easy_tier_active {
        // Without fakeip the client must hand the domain to the proxy
        // untouched; a resolved public answer could never be right.
        rules.insert(
            0,
            json!({
                "domain_suffix": [EASY_TIER_DNS_ZONE],
                "action": "reject",
            }),
        );
    }

    let mut dns = json!({
        "servers": servers,
        "rules": rules,
        "final": "dns-proxy",
    });
    if use_fakeip {
        dns["independent_cache"] = json!(true);
    }
    (dns, has_subscription_dns)
}

fn dns_override_server(rule: &DnsOverride, tag: &str) -> Value {
    let mut server = json!({
        "type": "udp",
        "tag": tag,
        "server": rule.server,
        "server_port": 53,
    });
    if rule.server.parse::<IpAddr>().is_err() {
        server["domain_resolver"] = json!("dns-direct");
    }
    server
}

/// The overrides that reach the config, each with the number its resolver is tagged with.
///
/// One function rather than three copies of the same `filter().enumerate()`, because the DNS
/// servers, the DNS routing rules and the route rules all name a resolver `dns-override-{index}`
/// by its position in this list. Three independent filters can drift apart — one gaining a check
/// the others do not — and the result is not an error but a renumbering: a host resolved by one
/// dedicated server and dialled under the rule written for another.
fn numbered_dns_overrides(
    overrides: &[DnsOverride],
) -> impl Iterator<Item = (usize, &DnsOverride)> {
    overrides
        .iter()
        .filter(|rule| rule.enabled && dns_override_representable(rule))
        .enumerate()
}

/// Whether this rule can be written at all.
///
/// The screen cannot produce an unusable kind and `normalize_dns_override_match` rejects one, but a
/// profile is a file and a synced snapshot is a document, so the config builder is the last place
/// that can refuse. What it refuses matters: a rule carrying only an `ip_cidr` condition is not
/// merely meaningless to a DNS lookup, it is applied to *every* forward lookup, because sing-box
/// treats the CIDR as a filter on the answer rather than a condition on the query
/// (`dns/router.go` skips it only for non-address queries, and `DefaultDNSRule::Match` sets
/// `IgnoreDestinationIPCIDRMatch`). Emitting one would send every name on the machine to this
/// rule's server. Skipping it costs one override; emitting it costs DNS.
fn dns_override_representable(rule: &DnsOverride) -> bool {
    dns_override_match_supported(rule.match_type)
}

/// Mirrors the numbering in [`numbered_dns_overrides`]. Returns the tag of the first override whose
/// rule covers an outbound server's hostname.
///
/// Uses the shared numbering rather than its own `filter().enumerate()`: the tag it returns is the
/// one `build_dns_config` wrote, and a filter kept here alone — as this one used to carry only
/// `enabled`, while the servers skipped unrepresentable rules — renumbers every override after the
/// first skipped one, pinning an outbound to a resolver that belongs to a different rule.
fn dns_override_tag_for_server(dns_overrides: &[DnsOverride], server: &str) -> Option<String> {
    if server.parse::<IpAddr>().is_ok() {
        return None;
    }
    let host = server.trim_end_matches('.').to_ascii_lowercase();
    numbered_dns_overrides(dns_overrides)
        .find(|(_, rule)| dns_override_matches(rule, &host))
        .map(|(index, _)| format!("dns-override-{index}"))
}

fn subscription_https_dns_server(value: &str) -> Option<Value> {
    let url = Url::parse(value.trim()).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let server = url.host_str()?.to_string();
    let path = if url.path().is_empty() {
        "/dns-query"
    } else {
        url.path()
    };
    let mut options = json!({
        "type": "https",
        "tag": "dns-subscription",
        "server": server,
        "server_port": url.port().unwrap_or(443),
        "path": path,
        "tls": {
            "enabled": true,
            "server_name": server,
        },
    });
    if server.parse::<IpAddr>().is_err() {
        options["domain_resolver"] = json!("dns-bootstrap");
    }
    Some(options)
}

fn custom_direct_dns_rule_to_value(rule: &CustomRule) -> Option<Value> {
    if rule.match_type == CustomRuleMatch::IpCidr {
        return None;
    }
    let value = normalize_custom_rule_value(rule.match_type, &rule.value).ok()?;
    Some(json!({
        rule.match_type.singbox_field(): [value],
        "action": "route",
        "server": "dns-direct",
        // Direct egress needs the host's real connectivity, so only IPv4 is
        // handed out. Many domestic apps (WeChat media uploads) prefer IPv6
        // and fail when the host has no IPv6 route.
        "strategy": "ipv4_only",
    }))
}

fn custom_rule_to_value(rule: &CustomRule) -> Option<Value> {
    let value = normalize_custom_rule_value(rule.match_type, &rule.value).ok()?;
    let mut object = Map::new();
    object.insert(rule.match_type.singbox_field().to_string(), json!([value]));
    object.insert("action".to_string(), json!("route"));
    object.insert("outbound".to_string(), json!(rule.action.outbound()));
    Some(Value::Object(object))
}

pub fn apply_proxy_group_selections(config: &mut Value, selections: &HashMap<String, String>) {
    let Some(outbounds) = config.get_mut("outbounds").and_then(Value::as_array_mut) else {
        return;
    };
    for outbound in outbounds {
        if outbound.get("type").and_then(Value::as_str) != Some("selector") {
            continue;
        }
        let Some(tag) = outbound.get("tag").and_then(Value::as_str) else {
            continue;
        };
        let Some(selected) = selections.get(tag) else {
            continue;
        };
        let valid = outbound
            .get("outbounds")
            .and_then(Value::as_array)
            .is_some_and(|outbounds| {
                outbounds
                    .iter()
                    .any(|value| value.as_str() == Some(selected))
            });
        if valid {
            outbound["default"] = Value::String(selected.clone());
        }
    }
}

pub fn extract_proxy_groups(config: &Value) -> Vec<ProxyGroup> {
    config
        .get("outbounds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|outbound| {
            let kind = match outbound.get("type").and_then(Value::as_str)? {
                "selector" => ProxyGroupKind::Selector,
                "urltest" => ProxyGroupKind::UrlTest,
                _ => return None,
            };
            let tag = outbound.get("tag").and_then(Value::as_str)?.to_string();
            let outbounds = outbound
                .get("outbounds")
                .and_then(Value::as_array)?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>();
            if outbounds.is_empty() {
                return None;
            }
            let selected = outbound
                .get("default")
                .and_then(Value::as_str)
                .filter(|selected| outbounds.iter().any(|item| item == selected))
                .unwrap_or(&outbounds[0])
                .to_string();
            Some(ProxyGroup {
                tag,
                kind,
                outbounds,
                selected,
            })
        })
        .collect()
}

fn node_to_outbound(
    node: &ProxyNode,
    dns_overrides: &[DnsOverride],
    easy_tier: Option<&EasyTierSettings>,
) -> Value {
    let mut object = Map::new();
    object.insert(
        "type".to_string(),
        json!(match node.protocol {
            ProxyProtocol::AnyTls => "anytls",
            ProxyProtocol::Hysteria2 => "hysteria2",
            ProxyProtocol::Vmess => "vmess",
            ProxyProtocol::Vless => "vless",
            ProxyProtocol::Trojan => "trojan",
            ProxyProtocol::Shadowsocks => "shadowsocks",
            ProxyProtocol::Http => "http",
            ProxyProtocol::Socks5 => "socks",
        }),
    );
    object.insert("tag".to_string(), json!(node.tag));
    object.insert("server".to_string(), json!(node.server));
    object.insert("server_port".to_string(), json!(node.port));
    // A node whose server lives on the overlay cannot be dialed over the
    // physical network. `detour` makes the node's own connection go through
    // EasyTier first, which is what lets a company SOCKS5 at an overlay
    // address serve as the exit while EasyTier supplies the path to it.
    if let Some(settings) = easy_tier {
        if easy_tier_carries_server(&node.server, settings) {
            object.insert("detour".to_string(), json!(EASY_TIER_OUTBOUND));
        }
    }
    // Defense in depth: normally the route-level `resolve` rule pre-resolves
    // the node host with the dedicated DNS before dialing, so this
    // `domain_resolver` never runs. It stays as a fallback for dial paths that
    // bypass route pre-resolution (e.g. sing-box resolving the literal server
    // field during startup validation or on future code paths).
    if let Some(tag) = dns_override_tag_for_server(dns_overrides, &node.server) {
        object.insert("domain_resolver".to_string(), json!(tag));
    }

    match &node.auth {
        ProxyAuth::None => {}
        ProxyAuth::UserPassword { username, password } => {
            object.insert("username".to_string(), json!(username));
            object.insert("password".to_string(), json!(password));
        }
        ProxyAuth::Password { password } => {
            object.insert("password".to_string(), json!(password));
        }
        ProxyAuth::Uuid {
            uuid,
            alter_id,
            flow,
        } => {
            object.insert("uuid".to_string(), json!(uuid));
            if node.protocol == ProxyProtocol::Vmess {
                object.insert("security".to_string(), json!("auto"));
                object.insert("alter_id".to_string(), json!(alter_id.unwrap_or(0)));
            }
            if let Some(flow) = flow {
                object.insert("flow".to_string(), json!(flow));
            }
        }
        ProxyAuth::Shadowsocks { method, password } => {
            object.insert("method".to_string(), json!(method));
            object.insert("password".to_string(), json!(password));
        }
    }

    if node.protocol == ProxyProtocol::Socks5 {
        object.insert("version".to_string(), json!("5"));
    }

    if node.protocol == ProxyProtocol::Hysteria2 {
        if let Some(options) = &node.hysteria2 {
            if let Some(up_mbps) = options.up_mbps {
                object.insert("up_mbps".to_string(), json!(up_mbps));
            }
            if let Some(down_mbps) = options.down_mbps {
                object.insert("down_mbps".to_string(), json!(down_mbps));
            }
            if let (Some(kind), Some(password)) = (&options.obfs, &options.obfs_password) {
                object.insert(
                    "obfs".to_string(),
                    json!({ "type": kind, "password": password }),
                );
            }
            // The URI carries hysteria's `start-end` ranges; the core's `server_ports`
            // wants the same list with colon separators.
            if let Some(server_ports) = &options.server_ports {
                let ranges: Vec<String> = server_ports
                    .split(',')
                    .map(str::trim)
                    .filter(|piece| !piece.is_empty())
                    .map(|piece| piece.replace('-', ":"))
                    .collect();
                if !ranges.is_empty() {
                    object.insert("server_ports".to_string(), json!(ranges));
                }
            }
        }
    }

    if node.tls.enabled {
        let mut tls = Map::new();
        tls.insert("enabled".to_string(), json!(true));
        tls.insert("insecure".to_string(), json!(node.tls.insecure));
        if let Some(server_name) = &node.tls.server_name {
            tls.insert("server_name".to_string(), json!(server_name));
        }
        if !node.tls.alpn.is_empty() {
            tls.insert("alpn".to_string(), json!(node.tls.alpn));
        }
        if let Some(fingerprint) = &node.tls.fingerprint {
            tls.insert(
                "utls".to_string(),
                json!({ "enabled": true, "fingerprint": fingerprint }),
            );
        }
        if let Some(public_key) = &node.tls.reality_public_key {
            tls.insert(
                "reality".to_string(),
                json!({
                    "enabled": true,
                    "public_key": public_key,
                    "short_id": node.tls.reality_short_id.clone().unwrap_or_default(),
                }),
            );
        }
        object.insert("tls".to_string(), Value::Object(tls));
    }

    let transport = transport_to_value(node);
    if !transport.is_null() {
        object.insert("transport".to_string(), transport);
    }
    Value::Object(object)
}

// Selectors can switch at runtime without rebuilding TUN routes, so every
// literal proxy endpoint must bypass the TUN from startup.
fn proxy_endpoint_routes(request: &ConnectionRequest) -> Vec<String> {
    let mut seen = HashSet::new();
    let node_endpoints = request
        .nodes
        .iter()
        .filter_map(|node| node.server.parse::<IpAddr>().ok())
        .chain(
            request
                .easy_tier
                .peers
                .iter()
                .filter_map(|peer| easy_tier_peer_ip(peer)),
        )
        .filter(|address| seen.insert(*address))
        .map(|address| match address {
            IpAddr::V4(address) => format!("{address}/32"),
            IpAddr::V6(address) => format!("{address}/128"),
        })
        .collect();
    node_endpoints
}

fn easy_tier_peer_ip(peer: &str) -> Option<IpAddr> {
    Url::parse(peer.trim())
        .ok()?
        .host_str()?
        .parse::<IpAddr>()
        .ok()
}

fn easy_tier_outbound(settings: &crate::EasyTierSettings) -> Value {
    let mut outbound = json!({
        "type": "easytier",
        "tag": EASY_TIER_OUTBOUND,
        "network_name": settings.network_name.trim(),
        "network_secret": settings.network_secret,
        "hostname": settings.hostname.trim(),
        "ipv4": settings.ipv4.trim(),
        "peers": settings
            .peers
            .iter()
            .map(|peer| peer.trim())
            .filter(|peer| !peer.is_empty())
            .collect::<Vec<_>>(),
        "tld_dns_zone": EASY_TIER_DNS_ZONE,
    });
    if settings.hostname.trim().is_empty() {
        outbound.as_object_mut().unwrap().remove("hostname");
    }
    if settings.ipv4.trim().is_empty() {
        outbound.as_object_mut().unwrap().remove("ipv4");
    }
    outbound
}

/// Whether a proxy node's own server is reached through the EasyTier overlay.
///
/// Literal IPv4 addresses are matched against the configured overlay CIDRs;
/// MagicDNS names use the same `et.net` zone the outbound resolves. Other
/// hostnames are left to the normal resolver: matching every domain would send
/// public nodes through the overlay too, which is not what a route list says.
fn easy_tier_carries_server(server: &str, settings: &EasyTierSettings) -> bool {
    let server = server.trim().trim_end_matches('.').to_ascii_lowercase();
    if server.is_empty() {
        return false;
    }
    if let Ok(IpAddr::V4(address)) = server.parse::<IpAddr>() {
        return settings
            .route_cidrs()
            .iter()
            .filter_map(|cidr| cidr.parse::<ipnet::Ipv4Net>().ok())
            .any(|network| network.contains(&address));
    }
    server == EASY_TIER_DNS_ZONE || server.ends_with(&format!(".{EASY_TIER_DNS_ZONE}"))
}

fn transport_to_value(node: &ProxyNode) -> Value {
    match node.transport.kind.as_str() {
        "ws" | "websocket" => json!({
            "type": "ws",
            "path": node.transport.path.clone().unwrap_or_else(|| "/".to_string()),
            "headers": node.transport.host.as_ref().map(|host| json!({ "Host": host })),
        }),
        "grpc" => json!({
            "type": "grpc",
            "service_name": node.transport.service_name.clone().unwrap_or_default(),
        }),
        "http" | "h2" => json!({
            "type": "http",
            "host": node.transport.host.as_ref().map(|host| vec![host]),
            "path": node.transport.path.clone().unwrap_or_else(|| "/".to_string()),
        }),
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_subscription;

    /// A request carrying `overrides` and nothing else that could interfere.
    ///
    /// Rule mode with TUN off: the DNS rules and the route rules both carry an override, and this
    /// is the one mode in which both are written, so a test that means to check both can.
    fn dns_request(overrides: Vec<DnsOverride>) -> ConnectionRequest {
        let nodes = parse_subscription(
            "vless://11111111-1111-1111-1111-111111111111@gpu.example.net:3080#GPU",
        )
        .nodes;
        ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: false,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: overrides,
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        }
    }

    #[test]
    fn builds_anytls_outbound() {
        let nodes = parse_subscription(
            "anytls://secret@edge.example.com:443?type=tcp&insecure=0&fp=chrome&sni=origin.example.com#AnyTLS",
        )
        .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Global,
            tun: false,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: Vec::new(),
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());
        let outbound = &config["outbounds"][0];
        assert_eq!(outbound["type"], "anytls");
        assert_eq!(outbound["password"], "secret");
        assert_eq!(outbound["tls"]["enabled"], true);
        assert_eq!(outbound["tls"]["server_name"], "origin.example.com");
        assert_eq!(outbound["tls"]["utls"]["fingerprint"], "chrome");
        assert!(outbound.get("transport").is_none());
    }

    #[test]
    fn dns_override_pins_domain_resolver_on_matching_outbound() {
        let nodes = parse_subscription(
            "vless://11111111-1111-1111-1111-111111111111@gpu.example.net:3080#GPU\n\
vless://22222222-2222-2222-2222-222222222222@other.example.com:443#Other",
        )
        .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: false,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: vec![DnsOverride {
                id: 1,
                match_type: CustomRuleMatch::DomainSuffix,
                enabled: true,
                domain_suffix: "example.net".to_string(),
                server: "192.0.2.53".to_string(),
            }],
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());
        assert_eq!(config["outbounds"][0]["domain_resolver"], "dns-override-0");
        assert!(config["outbounds"][1].get("domain_resolver").is_none());
        let route_rules = config["route"]["rules"].as_array().unwrap();
        assert_eq!(route_rules[1]["action"], "resolve");
        assert_eq!(route_rules[1]["server"], "dns-override-0");
        assert_eq!(route_rules[1]["domain_suffix"][0], "example.net");
        assert_eq!(route_rules[2]["action"], "route");
        assert_eq!(route_rules[2]["outbound"], "direct");
        let override_server = config["dns"]["servers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|server| server["tag"] == "dns-override-0")
            .expect("override server exists");
        assert_eq!(override_server["server"], "192.0.2.53");
    }

    /// Each kind writes *its own* field, and `dns_override-0` numbering is shared.
    ///
    /// Worth its weight in tests because the failure is silent in both directions. Hardcoding
    /// `domain_suffix` here would write a rule that matches more hosts than the user chose —
    /// `example.com` covering `a.example.com` — and a bare `field:` key in the macro would emit the
    /// literal string `"field"`, a rule sing-box ignores. Neither is a panic; both are a proxy
    /// quietly resolving things it should not.
    #[test]
    fn each_dns_override_kind_writes_its_own_match_field() {
        for (kind, field) in [
            (CustomRuleMatch::Domain, "domain"),
            (CustomRuleMatch::DomainSuffix, "domain_suffix"),
            (CustomRuleMatch::DomainKeyword, "domain_keyword"),
        ] {
            let config = build_singbox_config(
                &dns_request(vec![DnsOverride {
                    id: 1,
                    enabled: true,
                    match_type: kind,
                    domain_suffix: "example.net".to_string(),
                    server: "192.0.2.53".to_string(),
                }]),
                &SingBoxOptions::default(),
            );
            let route_rules = config["route"]["rules"].as_array().unwrap();
            assert_eq!(
                route_rules[1][field][0], "example.net",
                "{kind:?} route rule"
            );
            assert_eq!(
                route_rules[2][field][0], "example.net",
                "{kind:?} direct rule"
            );
            // The resolver selection is the same rule, or a host could be looked up by one
            // server and dialled under a rule written for another.
            let dns_rules = config["dns"]["rules"].as_array().unwrap();
            assert_eq!(dns_rules[0][field][0], "example.net", "{kind:?} dns rule");
            assert_eq!(dns_rules[0]["server"], "dns-override-0");
        }
    }

    /// An exact-domain rule must not become a suffix rule. This is the difference the user is
    /// paying for by choosing the kind, so it is asserted on matching rather than on JSON.
    #[test]
    fn an_exact_dns_override_covers_only_the_host_it_names() {
        let exact = DnsOverride {
            id: 1,
            enabled: true,
            match_type: CustomRuleMatch::Domain,
            domain_suffix: "example.net".to_string(),
            server: "192.0.2.53".to_string(),
        };
        let suffix = DnsOverride {
            match_type: CustomRuleMatch::DomainSuffix,
            ..exact.clone()
        };
        let keyword = DnsOverride {
            id: 3,
            enabled: true,
            match_type: CustomRuleMatch::DomainKeyword,
            domain_suffix: "example".to_string(),
            server: "192.0.2.53".to_string(),
        };

        assert!(dns_override_matches(&exact, "example.net"));
        assert!(
            !dns_override_matches(&exact, "gpu.example.net"),
            "an exact-domain override must not reach into subdomains"
        );
        assert!(dns_override_matches(&suffix, "example.net"));
        assert!(dns_override_matches(&suffix, "gpu.example.net"));
        assert!(
            !dns_override_matches(&suffix, "notexample.net"),
            "a suffix must be a whole label, not a substring"
        );
        // The keyword is a substring and so is wider than the suffix by design — `example` catches
        // `notexample.net`, which the suffix rule above refuses. That breadth is why the kind
        // exists, so it is asserted rather than tidied away.
        assert!(dns_override_matches(&keyword, "example.net"));
        assert!(dns_override_matches(&keyword, "notexample.net"));
        assert!(!dns_override_matches(&keyword, "apple.com"));
    }

    /// The one skip that protects DNS rather than tidying it up.
    ///
    /// A rule carrying only an `ip_cidr` condition is applied by sing-box to *every* forward
    /// lookup, because the address the CIDR would test does not exist yet at query time — it is
    /// used afterwards to filter the answer. Writing one out would route all of the machine's
    /// name resolution to this override's server. See the note on
    /// [`crate::model::dns_override_match_supported`].
    #[test]
    fn an_unrepresentable_dns_override_is_skipped_and_does_not_renumber_the_rest() {
        let usable = DnsOverride {
            id: 2,
            enabled: true,
            match_type: CustomRuleMatch::DomainSuffix,
            domain_suffix: "example.net".to_string(),
            server: "192.0.2.53".to_string(),
        };
        let config = build_singbox_config(
            &dns_request(vec![
                DnsOverride {
                    id: 1,
                    enabled: true,
                    match_type: CustomRuleMatch::IpCidr,
                    domain_suffix: "198.51.100.0/24".to_string(),
                    server: "203.0.113.9".to_string(),
                },
                usable,
            ]),
            &SingBoxOptions::default(),
        );

        let servers = config["dns"]["servers"].as_array().unwrap();
        assert!(
            !servers
                .iter()
                .any(|server| server["server"] == "203.0.113.9"),
            "an ip_cidr override reached the config and would take over every lookup"
        );
        // And the survivor keeps the number its rules refer to: the skipped rule must not shift
        // it, because both the DNS rule and the route rule name the tag by position.
        let dns_rules = config["dns"]["rules"].as_array().unwrap();
        assert_eq!(dns_rules[0]["domain_suffix"][0], "example.net");
        assert_eq!(dns_rules[0]["server"], "dns-override-0");
        assert!(servers
            .iter()
            .any(|server| server["tag"] == "dns-override-0"));
    }

    #[test]
    fn disabled_dns_override_does_not_pin_domain_resolver() {
        let nodes = parse_subscription(
            "vless://11111111-1111-1111-1111-111111111111@gpu.example.net:3080#GPU",
        )
        .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: false,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: vec![DnsOverride {
                id: 1,
                match_type: CustomRuleMatch::DomainSuffix,
                enabled: false,
                domain_suffix: "example.net".to_string(),
                server: "192.0.2.53".to_string(),
            }],
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());
        assert!(config["outbounds"][0].get("domain_resolver").is_none());
    }

    #[test]
    fn builds_selector_protocol_outbounds_and_china_split_rules() {
        let nodes = parse_subscription(
            "hysteria2://secret@hy.example.com:443?sni=hy.example.com#Fast\n\
vless://11111111-1111-1111-1111-111111111111@vl.example.com:443?type=ws&security=tls&sni=vl.example.com#Backup",
        )
        .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: true,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: Vec::new(),
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(
            &request,
            &SingBoxOptions {
                traffic_api_port: Some(17891),
                traffic_api_secret: Some("test-secret".to_string()),
                ..SingBoxOptions::default()
            },
        );

        assert_eq!(config["outbounds"][0]["type"], "hysteria2");
        assert_eq!(config["outbounds"][2]["type"], "selector");
        assert_eq!(config["inbounds"][1]["type"], "tun");
        assert_eq!(
            config["inbounds"][1]["address"],
            json!(["172.19.0.1/30", "fdfe:dcba:9876::1/126"])
        );
        assert_eq!(config["inbounds"][1]["mtu"], 1500);
        assert!(config["dns"].get("strategy").is_none());
        assert_eq!(config["route"]["final"], "proxy");
        assert_eq!(config["route"]["auto_detect_interface"], true);
        assert_eq!(config["route"]["rules"][0]["port"], 53);
        assert_eq!(config["route"]["rules"][1]["action"], "sniff");
        assert_eq!(
            config["route"]["rules"][2]["ip_is_private"],
            serde_json::Value::Bool(true)
        );
        assert_eq!(config["route"]["rules"][3]["rule_set"], "geosite-cn");
        assert_eq!(config["route"]["rules"][4]["rule_set"], "geoip-cn");
        assert_eq!(config["route"]["rule_set"][0]["type"], "remote");
        assert_eq!(config["route"]["rule_set"][0]["format"], "binary");
        assert_eq!(config["route"]["rule_set"][0]["download_detour"], "direct");
        assert_eq!(
            config["route"]["rule_set"][1]["url"],
            CHINA_GEOIP_RULE_SET_URL
        );
        assert_eq!(config["dns"]["final"], "dns-proxy");
        assert_eq!(config["dns"]["servers"][0]["type"], "local");
        assert_eq!(config["dns"]["servers"][1]["type"], "https");
        assert_eq!(config["dns"]["servers"][1]["tag"], "dns-bootstrap");
        assert_eq!(config["dns"]["servers"][1]["server"], "1.12.12.12");
        assert_eq!(config["dns"]["servers"][1]["tls"]["server_name"], "doh.pub");
        assert!(config["dns"]["servers"][1].get("detour").is_none());
        assert_eq!(config["dns"]["servers"][2]["server"], "1.1.1.1");
        assert_eq!(config["dns"]["servers"][2]["detour"], "proxy");
        assert_eq!(config["dns"]["servers"][3]["type"], "fakeip");
        assert_eq!(config["dns"]["servers"][3]["tag"], "dns-fakeip");
        assert_eq!(config["dns"]["servers"][3]["inet4_range"], "198.18.0.0/15");
        assert_eq!(config["dns"]["servers"][3]["inet6_range"], "fc00::/18");
        assert_eq!(config["dns"]["rules"][2]["rule_set"], "geosite-cn");
        assert_eq!(config["dns"]["rules"][2]["server"], "dns-direct");
        assert_eq!(config["dns"]["rules"][2]["strategy"], "ipv4_only");
        assert_eq!(
            config["dns"]["rules"][3]["query_type"],
            json!(["A", "AAAA"])
        );
        assert_eq!(config["dns"]["rules"][3]["server"], "dns-fakeip");
        assert_eq!(config["dns"]["independent_cache"], true);
        assert_eq!(config["route"]["default_domain_resolver"], "dns-bootstrap");
        assert_eq!(
            config["experimental"]["clash_api"]["external_controller"],
            "127.0.0.1:17891"
        );
    }

    #[test]
    fn global_and_direct_modes_do_not_load_split_rule_sets() {
        let nodes = parse_subscription(
            "vless://11111111-1111-1111-1111-111111111111@vl.example.com:443#Node",
        )
        .nodes;

        for (mode, expected_final) in [
            (TunnelMode::Global, "proxy"),
            (TunnelMode::Direct, "direct"),
        ] {
            let request = ConnectionRequest {
                selected_tag: nodes[0].tag.clone(),
                nodes: nodes.clone(),
                proxy_server_nameservers: Vec::new(),
                mode,
                tun: false,
                allow_lan: false,
                custom_rules: Vec::new(),
                dns_overrides: Vec::new(),
                config_script: None,
                group_selections: HashMap::new(),
                easy_tier: Default::default(),
            };
            let config = build_singbox_config(&request, &SingBoxOptions::default());

            assert_eq!(config["route"]["final"], expected_final);
            assert_eq!(config["route"]["auto_detect_interface"], false);
            assert!(config["dns"].get("strategy").is_none());
            assert_eq!(config["route"]["rules"].as_array().map(Vec::len), Some(1));
            assert!(config["route"]["rule_set"]
                .as_array()
                .is_some_and(Vec::is_empty));
            if mode == TunnelMode::Direct {
                assert_eq!(config["dns"]["final"], "dns-direct");
                assert_eq!(config["dns"]["servers"].as_array().map(Vec::len), Some(2));
                assert_eq!(config["route"]["default_domain_resolver"], "dns-bootstrap");
            } else {
                assert_eq!(config["dns"]["final"], "dns-proxy");
                assert_eq!(config["dns"]["servers"].as_array().map(Vec::len), Some(3));
                assert_eq!(config["route"]["default_domain_resolver"], "dns-bootstrap");
            }
        }
    }

    #[test]
    fn subscription_dns_resolves_proxy_endpoints_with_bootstrap_dns() {
        let nodes = parse_subscription(
            "anytls://secret@bilibili-image-cdn.juhazf.cn:50033?sni=example.com#AnyTLS",
        )
        .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: vec![
                "https://cdn.ookkzz.com/message-chat/hello-cn".to_string()
            ],
            mode: TunnelMode::Global,
            tun: false,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: Vec::new(),
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());
        let server = &config["dns"]["servers"][2];

        assert_eq!(
            config["route"]["default_domain_resolver"],
            "dns-subscription"
        );
        assert_eq!(server["tag"], "dns-subscription");
        assert_eq!(server["server"], "cdn.ookkzz.com");
        assert_eq!(server["path"], "/message-chat/hello-cn");
        assert_eq!(server["domain_resolver"], "dns-bootstrap");
        assert_eq!(config["dns"]["servers"][3]["tag"], "dns-proxy");
    }

    #[test]
    fn invalid_subscription_dns_falls_back_to_bootstrap_dns() {
        let nodes = parse_subscription(
            "vless://11111111-1111-1111-1111-111111111111@edge.example.com:443#Node",
        )
        .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: vec!["http://resolver.example.com/dns-query".to_string()],
            mode: TunnelMode::Global,
            tun: false,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: Vec::new(),
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());

        assert_eq!(config["route"]["default_domain_resolver"], "dns-bootstrap");
        assert_eq!(config["dns"]["servers"].as_array().map(Vec::len), Some(3));
    }

    #[test]
    fn hysteria2_port_hopping_reaches_the_core_config() {
        let nodes = parse_subscription(
            "hysteria2://secret@203.0.113.66:10086?sni=bing.com&insecure=1&mport=20000-50000,80-90#HY2",
        )
        .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: false,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: Vec::new(),
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());

        // The URI's dash ranges become the core's colon entries.
        assert_eq!(
            config["outbounds"][0]["server_ports"],
            serde_json::json!(["20000:50000", "80:90"])
        );
    }

    #[test]
    fn direct_domain_rules_use_local_dns_before_secure_dns_fallback() {
        let nodes =
            parse_subscription("hysteria2://secret@203.0.113.66:10086?sni=bing.com&insecure=1#HY2")
                .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: true,
            allow_lan: false,
            dns_overrides: Vec::new(),
            custom_rules: vec![
                CustomRule {
                    id: 1,
                    enabled: true,
                    match_type: CustomRuleMatch::DomainSuffix,
                    value: "*.corp.example".to_string(),
                    action: CustomRuleAction::Direct,
                },
                CustomRule {
                    id: 2,
                    enabled: true,
                    match_type: CustomRuleMatch::IpCidr,
                    value: "100.64.0.0/16".to_string(),
                    action: CustomRuleAction::Direct,
                },
            ],
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());
        let dns_rules = config["dns"]["rules"]
            .as_array()
            .expect("DNS rules should be an array");

        assert_eq!(dns_rules[2]["domain_suffix"], json!(["corp.example"]));
        assert_eq!(dns_rules[2]["server"], "dns-direct");
        assert_eq!(dns_rules[2]["strategy"], "ipv4_only");
        assert_eq!(dns_rules[3]["rule_set"], "geosite-cn");
        assert_eq!(dns_rules[3]["server"], "dns-direct");
        assert_eq!(dns_rules[3]["strategy"], "ipv4_only");
        assert_eq!(dns_rules[4]["server"], "dns-fakeip");
        assert_eq!(dns_rules.len(), 5);
    }

    #[test]
    fn direct_dns_is_ipv4_only_but_proxied_fakeip_keeps_both_families() {
        // WeChat prefers IPv6 for media uploads. Domains routed DIRECT must
        // never receive AAAA answers, otherwise the direct IPv6 dial fails on
        // hosts without real IPv6 connectivity (image send breaks). Proxied
        // domains keep the fake-ip AAAA range because the proxy dials them.
        let nodes = parse_subscription(
            "vless://11111111-1111-1111-1111-111111111111@vl.example.com:443#Node",
        )
        .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: true,
            allow_lan: false,
            dns_overrides: Vec::new(),
            custom_rules: vec![CustomRule {
                id: 1,
                enabled: true,
                match_type: CustomRuleMatch::DomainSuffix,
                value: "corp.example".to_string(),
                action: CustomRuleAction::Direct,
            }],
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());
        let rules = config["dns"]["rules"]
            .as_array()
            .expect("DNS rules should be an array");

        assert_eq!(rules[2]["domain_suffix"], json!(["corp.example"]));
        assert_eq!(rules[2]["server"], "dns-direct");
        assert_eq!(rules[2]["strategy"], "ipv4_only");
        assert_eq!(rules[3]["rule_set"], "geosite-cn");
        assert_eq!(rules[3]["server"], "dns-direct");
        assert_eq!(rules[3]["strategy"], "ipv4_only");
        let fakeip = rules
            .iter()
            .find(|rule| rule["server"] == "dns-fakeip")
            .expect("fakeip DNS rule should exist");
        assert!(fakeip.get("strategy").is_none());
        assert_eq!(config["dns"]["servers"][3]["inet6_range"], "fc00::/18");
    }

    #[test]
    fn fakeip_is_enabled_only_for_proxy_tun_configs() {
        let nodes = parse_subscription(
            "vless://11111111-1111-1111-1111-111111111111@vl.example.com:443#Node",
        )
        .nodes;
        let mut request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Global,
            tun: true,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: Vec::new(),
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let options = SingBoxOptions {
            cache_file: Some("/app-data/cache/sing-box.db".to_string()),
            ..SingBoxOptions::default()
        };
        let config = build_singbox_config(&request, &options);
        assert!(config["dns"]["servers"]
            .as_array()
            .is_some_and(|servers| { servers.iter().any(|server| server["tag"] == "dns-fakeip") }));
        assert_eq!(config["dns"]["independent_cache"], true);
        assert_eq!(config["experimental"]["cache_file"]["enabled"], true);
        assert_eq!(
            config["experimental"]["cache_file"]["path"],
            "/app-data/cache/sing-box.db"
        );
        assert_eq!(config["experimental"]["cache_file"]["store_fakeip"], true);

        request.tun = false;
        let config = build_singbox_config(&request, &options);
        assert!(config["dns"]["servers"]
            .as_array()
            .is_some_and(|servers| { servers.iter().all(|server| server["tag"] != "dns-fakeip") }));
        assert!(config["dns"].get("independent_cache").is_none());
        assert_eq!(config["experimental"]["cache_file"]["enabled"], true);
        assert_eq!(config["experimental"]["cache_file"]["store_fakeip"], false);

        request.tun = true;
        request.mode = TunnelMode::Direct;
        let config = build_singbox_config(&request, &options);
        assert_eq!(config["dns"]["final"], "dns-direct");
        assert_eq!(config["dns"]["servers"].as_array().map(Vec::len), Some(2));
        assert_eq!(config["experimental"]["cache_file"]["enabled"], true);
        assert_eq!(config["experimental"]["cache_file"]["store_fakeip"], false);
        assert!(config["dns"].get("independent_cache").is_none());
    }

    #[test]
    fn uses_validated_local_rule_set_cache_when_available() {
        let nodes = parse_subscription(
            "vless://11111111-1111-1111-1111-111111111111@vl.example.com:443#Node",
        )
        .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: false,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: Vec::new(),
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };
        let config = build_singbox_config(
            &request,
            &SingBoxOptions {
                rule_set_cache: Some(RuleSetCachePaths {
                    geosite: "/app-data/rules/geosite-cn.srs".to_string(),
                    geoip: "/app-data/rules/geoip-cn.srs".to_string(),
                }),
                ..SingBoxOptions::default()
            },
        );

        assert_eq!(config["route"]["rule_set"][0]["type"], "local");
        assert_eq!(
            config["route"]["rule_set"][0]["path"],
            "/app-data/rules/geosite-cn.srs"
        );
        assert_eq!(config["route"]["rule_set"][1]["type"], "local");
        assert_eq!(
            config["route"]["rule_set"][1]["path"],
            "/app-data/rules/geoip-cn.srs"
        );
        assert!(config["route"]["rule_set"][0]["url"].is_null());
    }

    #[test]
    fn custom_rules_keep_priority_and_map_to_native_singbox_fields() {
        let nodes = parse_subscription(
            "vless://11111111-1111-1111-1111-111111111111@vl.example.com:443#Node",
        )
        .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: false,
            allow_lan: false,
            dns_overrides: Vec::new(),
            custom_rules: vec![
                CustomRule {
                    id: 1,
                    enabled: true,
                    match_type: crate::CustomRuleMatch::DomainSuffix,
                    value: "*.Example.com".to_string(),
                    action: crate::CustomRuleAction::Proxy,
                },
                CustomRule {
                    id: 2,
                    enabled: true,
                    match_type: crate::CustomRuleMatch::IpCidr,
                    value: "203.0.113.9/24".to_string(),
                    action: crate::CustomRuleAction::Block,
                },
                CustomRule {
                    id: 3,
                    enabled: false,
                    match_type: crate::CustomRuleMatch::DomainKeyword,
                    value: "disabled".to_string(),
                    action: crate::CustomRuleAction::Direct,
                },
            ],
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());
        let rules = config["route"]["rules"]
            .as_array()
            .expect("route rules should be an array");

        assert_eq!(rules[2]["ip_is_private"], true);
        assert_eq!(rules[3]["domain_suffix"], json!(["example.com"]));
        assert_eq!(rules[3]["outbound"], "proxy");
        assert_eq!(rules[4]["ip_cidr"], json!(["203.0.113.0/24"]));
        assert_eq!(rules[4]["outbound"], "block");
        assert_eq!(rules[5]["rule_set"], "geosite-cn");
        assert_eq!(rules.len(), 7);
    }

    #[test]
    fn process_rules_map_to_process_name_and_process_path_fields() {
        let nodes = parse_subscription(
            "vless://11111111-1111-1111-1111-111111111111@vl.example.com:443#Node",
        )
        .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: false,
            allow_lan: false,
            dns_overrides: Vec::new(),
            custom_rules: vec![
                CustomRule {
                    id: 1,
                    enabled: true,
                    match_type: crate::CustomRuleMatch::ProcessName,
                    value: "Telegram".to_string(),
                    action: crate::CustomRuleAction::Direct,
                },
                CustomRule {
                    id: 2,
                    enabled: true,
                    match_type: crate::CustomRuleMatch::ProcessPath,
                    value: "/Applications/Telegram.app/Contents/MacOS/Telegram".to_string(),
                    action: crate::CustomRuleAction::Proxy,
                },
            ],
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());
        let rules = config["route"]["rules"]
            .as_array()
            .expect("route rules should be an array");

        assert_eq!(rules[3]["process_name"], json!(["Telegram"]));
        assert_eq!(rules[3]["outbound"], "direct");
        assert_eq!(
            rules[4]["process_path"],
            json!(["/Applications/Telegram.app/Contents/MacOS/Telegram"])
        );
        assert_eq!(rules[4]["outbound"], "proxy");
        assert_eq!(rules.len(), 7);

        let request_global = ConnectionRequest {
            mode: TunnelMode::Global,
            ..request
        };
        let config_global = build_singbox_config(&request_global, &SingBoxOptions::default());
        assert_eq!(
            config_global["route"]["rules"].as_array().map(Vec::len),
            Some(1)
        );
    }

    #[test]
    fn process_name_normalization_strips_path_to_basename() {
        let normalized = crate::normalize_custom_rule_value(
            crate::CustomRuleMatch::ProcessName,
            "/Applications/Telegram.app/Contents/MacOS/Telegram",
        )
        .expect("path should normalize to basename");
        assert_eq!(normalized, "Telegram");

        assert!(
            crate::normalize_custom_rule_value(crate::CustomRuleMatch::ProcessName, "").is_err()
        );
        assert!(
            crate::normalize_custom_rule_value(crate::CustomRuleMatch::ProcessName, "a b c")
                .is_ok()
        );

        let normalized_path = crate::normalize_custom_rule_value(
            crate::CustomRuleMatch::ProcessPath,
            "/Applications/Telegram.app/",
        )
        .expect("absolute path should be accepted");
        assert_eq!(normalized_path, "/Applications/Telegram.app");
        assert!(crate::normalize_custom_rule_value(
            crate::CustomRuleMatch::ProcessPath,
            "Telegram"
        )
        .is_err());
    }

    #[test]
    fn custom_rules_are_inactive_outside_rule_mode() {
        let nodes = parse_subscription(
            "vless://11111111-1111-1111-1111-111111111111@vl.example.com:443#Node",
        )
        .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Global,
            tun: false,
            allow_lan: false,
            dns_overrides: Vec::new(),
            custom_rules: vec![CustomRule {
                id: 1,
                enabled: true,
                match_type: crate::CustomRuleMatch::Domain,
                value: "example.com".to_string(),
                action: crate::CustomRuleAction::Block,
            }],
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());
        assert_eq!(config["route"]["rules"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn builds_http_and_socks_outbounds_and_excludes_all_ip_endpoints_from_tun() {
        let nodes = parse_subscription(
            "http://198.51.100.20:11080#Company\n\
socks5://alice:secret@127.0.0.1:1080#Socks",
        )
        .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: true,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: Vec::new(),
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());

        assert_eq!(config["outbounds"][0]["type"], "http");
        assert!(config["outbounds"][0].get("username").is_none());
        assert_eq!(config["outbounds"][1]["type"], "socks");
        assert_eq!(config["outbounds"][1]["version"], "5");
        assert_eq!(config["outbounds"][1]["username"], "alice");
        assert_eq!(
            config["inbounds"][1]["route_exclude_address"],
            json!(["198.51.100.20/32", "127.0.0.1/32"])
        );
    }

    #[test]
    fn tun_excludes_literal_endpoints_for_runtime_selection_without_inventing_domain_routes() {
        let mut nodes = parse_subscription(
            "http://proxy.example.com:8080#Domain\n\
http://192.0.2.10:8080#IPv4\n\
http://198.51.100.20:8080#IPv6\n\
http://192.0.2.10:8081#Duplicate",
        )
        .nodes;
        nodes[2].server = "2001:db8::7".to_string();
        let mut request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Global,
            tun: true,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: Vec::new(),
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());

        assert_eq!(
            config["inbounds"][1]["route_exclude_address"],
            json!(["192.0.2.10/32", "2001:db8::7/128"])
        );

        request.tun = false;
        let config = build_singbox_config(&request, &SingBoxOptions::default());
        assert_eq!(config["inbounds"].as_array().map(Vec::len), Some(1));
        assert!(config["inbounds"][0].get("route_exclude_address").is_none());
    }

    #[test]
    fn builds_https_proxy_as_http_outbound_with_tls() {
        let nodes =
            parse_subscription("https://alice:secret@proxy.example.com:8443?insecure=1#Secure")
                .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Global,
            tun: false,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: Vec::new(),
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: Default::default(),
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());

        assert_eq!(config["outbounds"][0]["type"], "http");
        assert_eq!(config["outbounds"][0]["tls"]["enabled"], true);
        assert_eq!(config["outbounds"][0]["tls"]["insecure"], true);
    }

    #[test]
    fn extracts_groups_and_applies_selector_defaults() {
        let mut config = json!({
            "outbounds": [
                {"type": "vless", "tag": "node-a"},
                {
                    "type": "selector",
                    "tag": "AI",
                    "outbounds": ["node-a", "direct"],
                    "default": "node-a"
                },
                {
                    "type": "urltest",
                    "tag": "Auto",
                    "outbounds": ["node-a"]
                }
            ]
        });
        apply_proxy_group_selections(
            &mut config,
            &HashMap::from([("AI".to_string(), "direct".to_string())]),
        );

        let groups = extract_proxy_groups(&config);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].tag, "AI");
        assert_eq!(groups[0].selected, "direct");
        assert_eq!(groups[1].kind, ProxyGroupKind::UrlTest);
        assert_eq!(groups[1].selected, "node-a");
    }

    /// A profile copied from a desktop carries its own et.net plumbing: a DNS
    /// override pointing at a machine-local resolver and a direct route rule
    /// for the zone. Inside the phone's tunnel neither can work; the EasyTier
    /// outbound must own the zone regardless of what the profile says.
    #[test]
    fn easy_tier_zone_survives_desktop_overrides() {
        let nodes = parse_subscription("socks5://127.0.0.1:1080#Local").nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: true,
            allow_lan: false,
            custom_rules: vec![CustomRule {
                id: 1,
                enabled: true,
                match_type: CustomRuleMatch::DomainSuffix,
                value: "et.net".to_string(),
                action: CustomRuleAction::Direct,
            }],
            dns_overrides: vec![DnsOverride {
                id: 1,
                match_type: CustomRuleMatch::DomainSuffix,
                enabled: true,
                domain_suffix: "et.net".to_string(),
                server: "100.100.100.101".to_string(),
            }],
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: crate::EasyTierSettings {
                enabled: true,
                network_name: "office".into(),
                network_secret: "secret".into(),
                hostname: "phone".into(),
                ipv4: String::new(),
                peers: vec!["wss://tier.example.com/".into()],
                routes: Vec::new(),
            },
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());

        let route_rules = config["route"]["rules"].as_array().unwrap();
        assert_eq!(route_rules[1]["domain_suffix"], json!(["et.net"]));
        assert_eq!(route_rules[1]["outbound"], EASY_TIER_OUTBOUND);
        let zone_route = route_rules
            .iter()
            .position(|rule| rule["domain_suffix"] == json!(["et.net"]))
            .unwrap();
        let override_resolve = route_rules
            .iter()
            .position(|rule| rule["action"] == "resolve")
            .unwrap();
        assert!(
            zone_route < override_resolve,
            "the zone must beat the override"
        );

        let dns_rules = config["dns"]["rules"].as_array().unwrap();
        assert_eq!(dns_rules[0]["domain_suffix"], json!(["et.net"]));
        assert_eq!(dns_rules[0]["server"], "dns-fakeip");
        assert_eq!(dns_rules[0]["strategy"], "ipv4_only");
    }

    /// Android sends no search domains, so a MagicDNS short name arrives
    /// bare ("hezz-m6"). A dotless-domain rule must hand it to the outbound
    /// ahead of the private-IP and final rules; the outbound falls back to
    /// a direct dial when the overlay does not know the name.
    #[test]
    fn easy_tier_routes_bare_hostnames() {
        let nodes = parse_subscription("socks5://127.0.0.1:1080#Local").nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: true,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: Vec::new(),
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: crate::EasyTierSettings {
                enabled: true,
                network_name: "office".into(),
                network_secret: "secret".into(),
                hostname: "phone".into(),
                ipv4: String::new(),
                peers: vec!["wss://tier.example.com/".into()],
                routes: Vec::new(),
            },
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());
        let rules = config["route"]["rules"].as_array().unwrap();
        let short_name = rules
            .iter()
            .position(|rule| rule["domain_regex"] == json!(["^[^.]+$"]))
            .expect("bare-hostname rule should exist");
        assert_eq!(rules[short_name]["outbound"], EASY_TIER_OUTBOUND);
        let private_direct = rules
            .iter()
            .position(|rule| rule["ip_is_private"] == true)
            .unwrap();
        assert!(short_name < private_direct);
    }

    #[test]
    fn easy_tier_overlay_routes_win_over_private_direct() {
        let nodes = parse_subscription("socks5://127.0.0.1:1080#Local").nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: true,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: Vec::new(),
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: crate::EasyTierSettings {
                enabled: true,
                network_name: "office".into(),
                network_secret: "secret".into(),
                hostname: "phone".into(),
                ipv4: "10.144.0.10/24".into(),
                peers: vec!["tcp://198.51.100.10:11010".into()],
                routes: Vec::new(),
            },
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());

        let outbound = config["outbounds"]
            .as_array()
            .expect("outbounds")
            .iter()
            .find(|outbound| outbound["tag"] == EASY_TIER_OUTBOUND)
            .expect("EasyTier outbound should be present");
        assert_eq!(outbound["type"], "easytier");
        assert_eq!(outbound["peers"], json!(["tcp://198.51.100.10:11010"]));

        let rules = config["route"]["rules"].as_array().expect("route rules");
        let sniff = rules
            .iter()
            .position(|rule| rule["action"] == "sniff")
            .expect("sniff should precede domain matching");
        let easy_tier = rules
            .iter()
            .position(|rule| rule["outbound"] == EASY_TIER_OUTBOUND && rule["ip_cidr"].is_array())
            .expect("overlay route should exist");
        let easy_tier_dns = rules
            .iter()
            .position(|rule| {
                rule["outbound"] == EASY_TIER_OUTBOUND && rule["domain_suffix"].is_array()
            })
            .expect("MagicDNS route should exist");
        let private_direct = rules
            .iter()
            .position(|rule| rule["ip_is_private"] == true)
            .expect("private direct rule should exist");
        assert_eq!(rules[easy_tier]["ip_cidr"], json!(["10.144.0.0/24"]));
        assert_eq!(rules[easy_tier_dns]["domain_suffix"], json!(["et.net"]));
        assert!(
            easy_tier_dns < sniff && sniff < easy_tier && easy_tier < private_direct,
            "MagicDNS must precede sniff, and sniff and the overlay CIDR must precede private direct"
        );
        assert_eq!(
            rules
                .iter()
                .filter(|rule| rule["action"] == "sniff")
                .count(),
            1,
            "Rule mode must not sniff twice when EasyTier is on"
        );
        assert_eq!(
            config["inbounds"][1]["route_exclude_address"],
            json!(["127.0.0.1/32", "198.51.100.10/32"])
        );
    }

    #[test]
    fn proxy_nodes_on_the_overlay_detour_through_easy_tier() {
        let nodes = parse_subscription(
            "socks5://10.144.0.2:1080#office\n\
             socks5://1.1.1.1:1080#public\n\
             socks5://proxy.et.net:1080#magic",
        )
        .nodes;
        let request = ConnectionRequest {
            selected_tag: nodes[0].tag.clone(),
            nodes,
            proxy_server_nameservers: Vec::new(),
            mode: TunnelMode::Rule,
            tun: true,
            allow_lan: false,
            custom_rules: Vec::new(),
            dns_overrides: Vec::new(),
            config_script: None,
            group_selections: HashMap::new(),
            easy_tier: crate::EasyTierSettings {
                enabled: true,
                network_name: "office".into(),
                network_secret: "secret".into(),
                hostname: "phone".into(),
                ipv4: "10.144.0.10/24".into(),
                peers: vec!["tcp://198.51.100.10:11010".into()],
                routes: Vec::new(),
            },
        };

        let config = build_singbox_config(&request, &SingBoxOptions::default());
        let outbounds = config["outbounds"].as_array().expect("outbounds");
        let find = |server: &str| {
            outbounds
                .iter()
                .find(|outbound| outbound["server"] == server)
                .expect("node outbound")
        };
        assert_eq!(find("10.144.0.2")["detour"], EASY_TIER_OUTBOUND);
        assert_eq!(find("proxy.et.net")["detour"], EASY_TIER_OUTBOUND);
        assert!(
            find("1.1.1.1").get("detour").is_none(),
            "a public node must keep dialing over the physical network"
        );
    }
}
